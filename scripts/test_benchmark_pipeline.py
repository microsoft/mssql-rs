# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Benchmark ref handling, executed with mocked network and build commands."""

import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

import pytest
import yaml

_ROOT = Path(__file__).parents[1]
_BASH = shutil.which("bash")
_PR_SHA = "a" * 40
_BASELINE_SHA = "b" * 40
_PUBLIC_URL = "https://github.com/microsoft/mssql-rs.git"


@pytest.fixture
def steps():
    pipeline = yaml.safe_load(
        (_ROOT / ".pipeline" / "benchmark-pipeline.yml").read_text(encoding="utf-8")
    )
    return pipeline["stages"][0]["jobs"][0]["steps"]


def named(steps, display_name):
    return next(step for step in steps if step.get("displayName") == display_name)


@pytest.fixture
def run_script(tmp_path):
    if _BASH is None:
        if os.environ.get("REQUIRE_BASH_TESTS") == "1":
            pytest.fail("Bash is required for enforced benchmark regression tests")
        pytest.skip("Bash is required")

    def run(script, **env):
        # Only check-ref-format uses real Git; no fetch, checkout, or build can escape.
        mocks = r"""
git() {
  printf 'git' >> commands.log
  printf '\t%s' "$@" >> commands.log
  printf '\n' >> commands.log
  case "$1" in
    check-ref-format) command git "$@" ;;
    rev-parse)
      case "$3" in
        'HEAD^{commit}') printf '%s\n' "$MOCK_PR_SHA" ;;
        'FETCH_HEAD^{commit}') printf '%s\n' "$MOCK_BASELINE_SHA" ;;
        *) return 97 ;;
      esac ;;
    fetch)
      printf 'prompt\t%s\n' "$GIT_TERMINAL_PROMPT" >> commands.log
      return "$MOCK_FETCH_STATUS" ;;
    checkout) return "$MOCK_CHECKOUT_STATUS" ;;
    *) return 98 ;;
  esac
}
cargo() {
  printf 'cargo' >> commands.log
  printf '\t%s' "$@" >> commands.log
  printf '\n' >> commands.log
}
"""
        inputs = {
            "BUILD_REASON": "Manual",
            "PR_TARGET_REF": "$(System.PullRequest.TargetBranch)",
            "MANUAL_BASELINE_REF": "main",
            "MOCK_PR_SHA": _PR_SHA,
            "MOCK_BASELINE_SHA": _BASELINE_SHA,
            "MOCK_FETCH_STATUS": "0",
            "MOCK_CHECKOUT_STATUS": "0",
            **env,
        }
        # WSL launchers do not forward arbitrary Windows environment variables.
        exports = ""
        for key, value in inputs.items():
            # Git Bash's igncr option can discard literal CRs even inside quotes.
            quoted = shlex.quote(value).replace("\r", "'$'\\r''")
            exports += f"export {key}={quoted}\n"
        script_path = tmp_path / "run-step.sh"
        script_path.write_text(exports + mocks + script, encoding="utf-8", newline="\n")
        result = subprocess.run(
            [_BASH, script_path.name], cwd=tmp_path,
            capture_output=True, text=True, timeout=30,
        )
        log = tmp_path / "commands.log"
        commands = [line.split("\t") for line in log.read_text().splitlines()] if log.exists() else []
        assert not (tmp_path / "injected").exists()
        return result, commands

    return run


def test_bash_script_uses_lf_newlines(run_script, tmp_path):
    result, _ = run_script("printf 'first\\n'\nprintf 'second\\n'\n")
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout == "first\nsecond\n"
    assert b"\r" not in (tmp_path / "run-step.sh").read_bytes()


@pytest.mark.parametrize("reason, expected", [
    ("PullRequest", ["--smoke"]), ("Schedule", []), ("Manual", []),
])
def test_mars_binding_job_dispatches_real_template(run_script, reason, expected):
    pipeline = yaml.safe_load((_ROOT / ".pipeline/benchmark-pipeline.yml").read_text(encoding="utf-8"))
    job = next(item for item in pipeline["stages"][0]["jobs"] if "template" in item)
    template = yaml.safe_load((_ROOT / ".pipeline" / job["template"]).read_text(encoding="utf-8"))
    run = next(s for s in template["jobs"][0]["steps"] if "run_mars_binding_benchmarks.py" in s.get("bash", ""))
    result, _ = run_script(
        'source() { :; }\nfnm() { :; }\npython() { printf "arg:%s\\n" "$@"; }\n' + run["bash"],
        AGENT_TEMPDIRECTORY="unused", BUILD_REASON=reason, RESULTS="results with spaces",
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.splitlines() == [
        "arg:" + arg for arg in ["scripts/run_mars_binding_benchmarks.py", *expected, "--out", "results with spaces"]
    ]


def test_criterion_job_stays_mars_off_and_checks_its_evidence(steps, run_script, tmp_path):
    for name in ("Baseline benchmarks ($(BASELINE_BRANCH))", "PR benchmarks"):
        env = named(steps, name)["env"]
        assert (env["BENCH_MARS"], env["BENCH_REQUIRE_SERVER"]) == ("off", "1")
    (tmp_path / "target" / "criterion").mkdir(parents=True)
    compare = named(steps, "Compare results")["script"].replace("$(Build.ArtifactStagingDirectory)", "staging")
    critcmp = 'critcmp() { { printf critcmp; printf "\\t%s" "$@"; printf "\\n"; } >> commands.log; }\n'
    result, commands = run_script(critcmp + compare)
    assert result.returncode == 0, result.stdout + result.stderr
    assert commands == [
        ["critcmp", "base", "pr"],
        ["cargo", "run", "--quiet", "--release", "-p", "mssql-tds-bench", "--bin", "native-perf", "--",
         "check", "target/criterion", "perf", "base", "pr", "staging/benchmarks/comparison.txt"],
    ]
    # A rejected comparison must stop the job before its samples are published.
    shutil.rmtree(tmp_path / "staging")
    result, _ = run_script(critcmp + "cargo() { return 3; }\n" + compare)
    assert result.returncode == 3 and not (tmp_path / "staging" / "benchmarks" / "criterion").exists()

    smoke = named(steps, "Smoke-test negotiated MARS pairs and overlapping requests")
    assert smoke["env"]["RESULTS"] == "$(Build.ArtifactStagingDirectory)/benchmarks"
    (tmp_path / "commands.log").unlink()
    result, commands = run_script(smoke["script"], RESULTS="results dir")
    assert result.returncode == 0, result.stdout + result.stderr
    assert commands == [["cargo", "run", "--quiet", "--release", "-p", "mssql-tds-bench", "--bin", "native-perf",
                         "--", "pairs", "smoke", "results dir"]]


@pytest.mark.parametrize("tests_pass", [True, False])
def test_binding_job_smoke_tests_the_in_tree_odbc_driver_on_prs(run_script, tmp_path, tests_pass):
    template = yaml.safe_load((_ROOT / ".pipeline/templates/mars-binding-benchmarks.yml").read_text(encoding="utf-8"))
    step = named(template["jobs"][0]["steps"],
                 "Verify ODBC latency pair and overlapping statements with the in-tree driver")
    assert step["condition"] == "and(succeeded(), eq(variables['Build.Reason'], 'PullRequest'))"
    # The harness's own unit tests run from the build directory before the smoke.
    tests = tmp_path / "agent tmp" / "odbc-mars-pr" / "mssql_odbc_bench_tests"
    tests.parent.mkdir(parents=True)
    tests.write_text(f"#!/bin/sh\nprintf 'mssql_odbc_bench_tests\\n' >> commands.log\nexit {0 if tests_pass else 1}\n",
                     encoding="utf-8", newline="\n")
    tests.chmod(0o755)
    mocks = r"""
root="$PWD"
record() { { printf '%s' "$1"; shift; printf '\t%s' "$@"; printf '\n'; } >> "$root/commands.log"; }
sudo() { :; }
cmake() { record cmake "$@"; }
python3() { record python3 "$@"; }
bash() { record bash "$@"; echo /drivers/libmssqlodbc.so; }
"""
    result, commands = run_script(mocks + step["bash"], AGENT_TEMPDIRECTORY="agent tmp", RESULTS="results")
    built = [
        ["cargo", "build", "--release", "--frozen", "-p", "mssqlodbc"],
        ["bash", "mssql-odbc/scripts/finalize-artifact.sh", "release"],
        ["cmake", "-S", "mssql-odbc-bench", "-B", "agent tmp/odbc-mars-pr", "-DCMAKE_BUILD_TYPE=Release"],
        ["cmake", "--build", "agent tmp/odbc-mars-pr", "--target", "mssql_odbc_bench", "mssql_odbc_bench_tests",
         "--parallel"],
        ["mssql_odbc_bench_tests"],
    ]
    if not tests_pass:
        assert result.returncode == 1, result.stdout + result.stderr
        assert commands == built
        return
    assert result.returncode == 0, result.stdout + result.stderr
    assert commands == built + [
        ["python3", "mssql-odbc-bench/perf-lab/run-mars-pairs.py", "--smoke", "--benchmark",
         "agent tmp/odbc-mars-pr/mssql_odbc_bench", "--driver", "/drivers/libmssqlodbc.so", "--output-dir",
         "results/odbc"],
    ]


def test_windows_native_perf_launcher_is_not_the_bench_profile_executable(tmp_path):
    shell = shutil.which("powershell") or shutil.which("pwsh")
    if os.name != "nt" and not (shell and shutil.which("cargo")):
        pytest.skip("Requires PowerShell and Cargo to exercise the Windows launcher")
    assert shell, "The Windows lab launcher requires PowerShell"
    shutil.copyfile(_ROOT / "rust-toolchain.toml", tmp_path / "rust-toolchain.toml")
    (tmp_path / "Cargo.toml").write_text(
        '[workspace]\n[package]\nname = "mssql-tds-bench"\nversion = "0.0.0"\nedition = "2024"\n'
        '[[bin]]\nname = "native-perf"\npath = "probe.rs"\n', encoding="utf-8",
    )
    (tmp_path / "probe.rs").write_text(
        'fn main() {\n'
        '    println!("{}", std::env::current_exe().unwrap().display());\n'
        '    for arg in std::env::args().skip(1) { println!("{arg}"); }\n}\n',
        encoding="utf-8",
    )
    runner = _ROOT / "mssql-tds-bench/perf-lab/run-benchmarks.ps1"
    env = {**os.environ, "RUNNER": str(runner), "CARGO_TARGET_DIR": str(tmp_path / "target"),
           "CARGO_NET_OFFLINE": "true"}

    def output(*cmd):
        result = subprocess.run(cmd, cwd=tmp_path, env=env, capture_output=True, text=True, timeout=90)
        assert result.returncode == 0, result.stderr
        return result.stdout.splitlines()

    # Load just the launcher: the full lab script swaps source trees and needs SQL Server.
    launcher, *args = output(shell, "-NoProfile", "-Command", r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
foreach ($name in 'Invoke-Native', 'Invoke-NativePerf') {
    $fn = $ast.Find({ param($n)
        $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name
    }, $true)
    . ([scriptblock]::Create($fn.Extent.Text))
}
Invoke-NativePerf pairs full 'results with spaces'
""")
    assert args == ["pairs", "full", "results with spaces"]
    bench, = output("cargo", "run", "--quiet", "--profile", "bench", "--bin", "native-perf")
    assert not Path(launcher).samefile(bench), f"the nested benchmark build would replace {launcher}"


@pytest.mark.parametrize("pinned", [True, False])
def test_windows_lab_bench_builds_pass_cargo_options_intact(tmp_path, pinned):
    shell = shutil.which("powershell") or shutil.which("pwsh")
    if os.name != "nt" and not shell:
        pytest.skip("Requires PowerShell to exercise the Windows lab runner")
    assert shell, "The Windows lab runner requires PowerShell"
    # A native stand-in for cargo: PowerShell splats into functions differently.
    record = tmp_path / "record.py"
    record.write_text(
        "import json, os, sys\n"
        "with open(os.environ['CARGO_ARGV_LOG'], 'a', encoding='utf-8') as log:\n"
        "    log.write(json.dumps(sys.argv[1:]) + '\\n')\n"
        "print(json.dumps({'executable': 'probe', 'target': {'name': 'probe', 'kind': ['bench']}}))\n",
        encoding="utf-8",
    )
    if os.name == "nt":
        (tmp_path / "cargo.cmd").write_text(f'@"{sys.executable}" "{record}" %*\n', encoding="utf-8")
    else:
        shim = tmp_path / "cargo"
        shim.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{record}" "$@"\n', encoding="utf-8")
        shim.chmod(0o755)
    log = tmp_path / "argv.jsonl"
    env = {**os.environ, "RUNNER": str(_ROOT / "mssql-tds-bench/perf-lab/run-benchmarks.ps1"),
           "CARGO_ARGV_LOG": str(log), "PINNED": str(pinned),
           "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}"}

    # Load just the build helpers: the full lab script swaps source trees and needs SQL Server.
    result = subprocess.run([shell, "-NoProfile", "-NonInteractive", "-Command", r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
foreach ($name in 'Invoke-Native', 'Invoke-CompileBenches', 'Get-BenchBinaries') {
    $fn = $ast.Find({ param($n)
        $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name
    }, $true)
    . ([scriptblock]::Create($fn.Extent.Text))
}
$pinned = $env:PINNED -eq 'True'
Invoke-CompileBenches 'target-base' 'baseline' -Pinned:$pinned
$bins = Get-BenchBinaries 'target-base' -Pinned:$pinned
if ($bins['probe'] -ne 'probe') { throw 'the bench binary was not parsed' }
"""], cwd=tmp_path, env=env, capture_output=True, text=True, timeout=60)
    assert result.returncode == 0, result.stdout + result.stderr
    features = ["--no-default-features"] if pinned else []
    assert [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()] == [
        ["bench", "-p", "mssql-tds-bench", "--no-run", *features],
        ["bench", "-p", "mssql-tds-bench", "--no-run", *features, "--message-format=json"],
    ]


def test_linux_tds_lab_keeps_its_hosts_kernel_with_the_results(run_script, tmp_path):
    runner = _ROOT / "mssql-tds-bench/perf-lab/run-benchmarks.sh"
    lines = [line.strip() for line in runner.read_text(encoding="utf-8").splitlines()]
    assert lines.count('record_host_kernel "$RESULTS_DIR"') == 1
    result, _ = run_script(_shell_functions("record_host_kernel", runner=runner)
                           + "mkdir results\nrecord_host_kernel results\nuname -a > kernel.txt\n")
    assert result.returncode == 0, result.stdout + result.stderr
    kernel = (tmp_path / "kernel.txt").read_text(encoding="utf-8").strip()
    assert kernel
    assert (tmp_path / "results" / "host.txt").read_text(encoding="utf-8") == f"{kernel}\n"
    assert result.stdout == f">>> Host kernel: {kernel}\n"


def test_windows_tds_lab_keeps_its_hosts_build_with_the_results(tmp_path):
    runner = _ROOT / "mssql-tds-bench/perf-lab/run-benchmarks.ps1"
    lines = [line.strip() for line in runner.read_text(encoding="utf-8").splitlines()]
    assert lines.count("Write-HostKernel $ResultsDir") == 1
    if os.name != "nt":
        pytest.skip("Requires the Windows build that `ver` reports")
    shell = shutil.which("powershell") or shutil.which("pwsh")
    assert shell, "The Windows lab runner requires PowerShell"
    results = tmp_path / "results"
    results.mkdir()
    env = {**os.environ, "RUNNER": str(runner), "RESULTS": str(results)}
    # Load just the record: the full lab script swaps source trees and needs SQL Server.
    result = subprocess.run([shell, "-NoProfile", "-NonInteractive", "-Command", r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
$fn = $ast.Find({ param($n)
    $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Write-HostKernel'
}, $true)
. ([scriptblock]::Create($fn.Extent.Text))
Write-HostKernel $env:RESULTS
"""], cwd=tmp_path, env=env, capture_output=True, text=True, timeout=60)
    assert result.returncode == 0, result.stdout + result.stderr
    record = (results / "host.txt").read_text(encoding="utf-8")
    # The OS's own version, not `ver`'s, is the oracle for the build.
    version = sys.getwindowsversion()
    match = re.fullmatch(r"Microsoft Windows \[\S+ (\d+\.\d+\.\d+)\.\d+\]\n", record)
    assert match and match.group(1) == f"{version.major}.{version.minor}.{version.build}", record
    assert result.stdout.splitlines() == [f">>> Host kernel: {record.strip()}"]


def test_scheduled_mars_targets_match_both_fuzz_manifests_and_have_seeds():
    stages = yaml.safe_load((_ROOT / ".pipeline/templates/validation-stages.yml").read_text(encoding="utf-8"))
    fuzz = next(stage for stage in stages["stages"] if stage["displayName"] == "Fuzz Testing Stage")
    registered = []
    for job in fuzz["jobs"]:
        for step in job["steps"]:
            args = step.get("parameters", {})
            target = args.get("fuzzTarget", "")
            if target.startswith("fuzz_mars_"):
                assert step["template"] == "fuzz-template.yml" and args["retainedSeeds"] is True
                assert args["fuzzDurationSeconds"] > 0
                registered.append((args["fuzzDir"], target))
    expected = []
    for directory in ("mssql-tds/fuzz", "mssql-odbc/fuzz"):
        manifest = (_ROOT / directory / "Cargo.toml").read_text(encoding="utf-8")
        targets = re.findall(r'^name = "(fuzz_mars_[^"]+)"$', manifest, re.MULTILINE)
        assert targets, directory
        for target in targets:
            assert any(p.is_file() for p in (_ROOT / directory / "seeds" / target).iterdir())
            expected.append((directory, target))
    assert sorted(registered) == sorted(expected)


def _mars_fuzz_targets():
    targets = []
    for directory in ("mssql-tds/fuzz", "mssql-odbc/fuzz"):
        manifest = (_ROOT / directory / "Cargo.toml").read_text(encoding="utf-8")
        targets += [(directory, t) for t in re.findall(r'^name = "(fuzz_mars_[^"]+)"$', manifest, re.M)]
    return targets


def test_linux_pr_container_runs_every_test_of_every_mars_fuzz_target():
    stages = yaml.safe_load((_ROOT / ".pipeline/templates/validation-stages.yml").read_text(encoding="utf-8"))
    build = next(stage for stage in stages["stages"] if stage["stage"] == "Build")
    linux = next(job for job in build["jobs"] if job.get("job") == "Build_Linux")
    assert any(step.get("template") == "build-template-container.yml" for step in linux["steps"])
    container = (_ROOT / ".pipeline/templates/build-template-container.yml").read_text(encoding="utf-8")
    assert '-e IS_PR_BUILD="$IS_PR_BUILD"' in container and "containerized-build.sh" in container

    script = (_ROOT / ".pipeline/scripts/containerized-build.sh").read_text(encoding="utf-8")
    block = re.search(r'if \[ "\$IS_PR_BUILD" = "true" \]; then\n(.*?)\nfi', script, re.S).group(1)
    replayed = []
    for line in block.replace("\\\n", " ").splitlines():
        if "cargo nextest run" not in line:
            continue
        words = line.split()
        # A filter would leave the generated cases, or a renamed test, unrun.
        assert "-E" not in words and "--no-tests=fail" in words, line
        directory = words[words.index("--manifest-path") + 1].removesuffix("/Cargo.toml")
        replayed += [(directory, words[i + 1]) for i, word in enumerate(words) if word == "--bin"]

    targets = _mars_fuzz_targets()
    assert len(targets) == 3 and sorted(replayed) == sorted(targets)
    for directory, target in targets:
        manifest = tomllib.loads((_ROOT / directory / "Cargo.toml").read_text(encoding="utf-8"))
        entry = next(entry for entry in manifest["bin"] if entry["name"] == target)
        assert entry.get("test") is True, f"{target} builds no tests"
        source = (_ROOT / directory / "fuzz_targets" / f"{target}.rs").read_text(encoding="utf-8")
        for kind in ("retained_", "generated_"):
            assert re.search(rf"#\[test\]\s*fn {kind}\w+", source), f"{target} lacks a {kind} test"


def _fuzz_step(name):
    steps = yaml.safe_load((_ROOT / ".pipeline/templates/fuzz-template.yml").read_text(encoding="utf-8"))["steps"]
    script = named(steps, name)["bash"]
    for parameter, value in (("fuzzDir", "fuzz"), ("fuzzTarget", "fuzz_x"), ("fuzzDurationSeconds", "5")):
        script = script.replace(f"${{{{ parameters.{parameter} }}}}", value)
    return script


@pytest.mark.parametrize("seeds", [0, 2])
def test_fuzz_setup_requires_the_retained_seeds(run_script, tmp_path, seeds):
    (tmp_path / "fuzz" / "seeds" / "fuzz_x").mkdir(parents=True)
    for i in range(seeds):
        (tmp_path / "fuzz" / "seeds" / "fuzz_x" / f"seed-{i}").write_bytes(b"x")
    result, _ = run_script(_fuzz_step("Setup Fuzz Corpus"), RETAINED_SEEDS="true")
    if not seeds:
        assert result.returncode != 0, result.stdout + result.stderr
        return
    assert result.returncode == 0, result.stdout + result.stderr
    assert "Using 2 retained seeds" in result.stdout and (tmp_path / "fuzz" / "corpus" / "fuzz_x").is_dir()


@pytest.mark.parametrize("retained", [True, False])
@pytest.mark.parametrize("status, crash, expected", [(0, False, 0), (77, False, 77), (0, True, 1)])
def test_fuzz_run_fails_on_fuzzer_failures_and_crash_artifacts(run_script, tmp_path, retained, status, crash, expected):
    (tmp_path / "fuzz").mkdir()
    cargo = r"""
root="$PWD"
cargo() {
  { printf 'cargo\t%s' "$RUSTFLAGS"; printf '\t%s' "$@"; printf '\n'; } >> "$root/commands.log"
  if [ "$CRASH" = 1 ]; then mkdir -p artifacts/fuzz_x && : > artifacts/fuzz_x/crash-1; fi
  return "$STATUS"
}
"""
    result, commands = run_script(cargo + _fuzz_step("Run Fuzzer"), RETAINED_SEEDS=str(retained).lower(),
                                  STATUS=str(status), CRASH=str(int(crash)))
    assert result.returncode == expected, result.stdout + result.stderr
    corpus = ["corpus/fuzz_x", "seeds/fuzz_x"] if retained else []
    options = [] if retained else ["-fork=1", "-ignore_crashes=0", "-ignore_timeouts=0", "-ignore_ooms=0"]
    assert commands == [["cargo", "--cfg fuzzing", "+nightly", "fuzz", "run", "fuzz_x", *corpus, "--",
                         "-max_total_time=5", "-timeout=10", *options]]


# Linux validation builds in containers, so build-template.yml's Linux branch never
# runs. These steps predate MARS and are left to main; nothing may join them.
_UNSELECTED_LEGACY_STEPS = {
    "Install Fuzz Dependencies",
    "Build Fuzz Targets",
    "Build ODBC Fuzz Targets",
    "Run Python Tests (mssql-py-core)",
}


def test_build_template_steps_sit_in_branches_a_caller_selects():
    selected = set()

    def callers(node):
        if isinstance(node, dict):
            if str(node.get("template", "")).rsplit("/", 1)[-1] == "build-template.yml":
                selected.add((node.get("parameters") or {}).get("osType"))
            for value in node.values():
                callers(value)
        elif isinstance(node, list):
            for value in node:
                callers(value)

    for path in (_ROOT / ".pipeline").rglob("*.yml"):
        callers(yaml.safe_load(path.read_text(encoding="utf-8")))

    branches = {}

    def steps(node, os_type):
        if isinstance(node, list):
            for value in node:
                steps(value, os_type)
        elif isinstance(node, dict):
            for key, value in node.items():
                if str(key).startswith("${{"):
                    match = re.search(r"\beq\(parameters\.osType, '(\w+)'\)", key)
                    steps(value, match.group(1) if match else os_type)
            if os_type and "displayName" in node:
                branches.setdefault(os_type, []).append(node["displayName"])

    template = yaml.safe_load((_ROOT / ".pipeline/templates/build-template.yml").read_text(encoding="utf-8"))
    steps(template["steps"], None)
    assert selected & set(branches), (selected, sorted(branches))
    unselected = {name for os_type, names in branches.items() if os_type not in selected for name in names}
    assert unselected <= _UNSELECTED_LEGACY_STEPS, unselected - _UNSELECTED_LEGACY_STEPS


_ODBC_LAB = _ROOT / "mssql-odbc-bench" / "perf-lab"
_RECORDED_ENV = ("ODBC_BENCH_", "RUSTUP_TOOLCHAIN", "CARGO_TARGET_DIR")
# A native command that records its role (the script's name), directory, argv and
# the build/benchmark environment, then prints <ROLE>_STDOUT and exits <ROLE>_EXIT.
_RECORDER = (
    "import json, os, sys\n"
    "role = os.path.splitext(os.path.basename(sys.argv[0]))[0]\n"
    f"env = {{k: v for k, v in os.environ.items() if k.startswith({_RECORDED_ENV!r})}}\n"
    "with open(os.environ['RECORD_LOG'], 'a', encoding='utf-8') as log:\n"
    "    log.write(json.dumps({'role': role, 'cwd': os.path.basename(os.getcwd()), 'args': sys.argv[1:],\n"
    "                          'env': env}) + '\\n')\n"
    "sys.stdout.write(os.environ.get(role.upper() + '_STDOUT', ''))\n"
    "sys.exit(int(os.environ.get(role.upper() + '_EXIT', '0')))\n"
)


def _shell_functions(*names, runner=_ODBC_LAB / "run-benchmarks.sh"):
    text = runner.read_text(encoding="utf-8")
    return "".join(re.search(rf"^{name}\(\) \{{\n.*?^\}}\n", text, re.M | re.S).group(0) for name in names)


def _recorded_commands(tmp_path, *roles):
    # Shims on PATH; the recorder scripts stay off it so no extension can shadow a shim.
    bin_dir, recorders = tmp_path / "bin", tmp_path / "recorders"
    bin_dir.mkdir()
    recorders.mkdir()
    for role in (*roles, "compare"):
        (recorders / f"{role}.py").write_text(_RECORDER, encoding="utf-8")
    for role in roles:
        if os.name == "nt":
            (bin_dir / f"{role}.cmd").write_text(f'@"{sys.executable}" "{recorders / role}.py" %*\n', encoding="utf-8")
        else:
            shim = bin_dir / role
            shim.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{recorders / role}.py" "$@"\n', encoding="utf-8")
            shim.chmod(0o755)
    system = os.path.join(os.environ.get("SystemRoot", ""), "System32") if os.name == "nt" else "/usr/bin:/bin"
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(_RECORDED_ENV)}
    env.update(PATH=f"{bin_dir}{os.pathsep}{system}", RECORD_LOG=str(tmp_path / "record.jsonl"))
    return bin_dir, recorders, env


def _records(tmp_path):
    log = tmp_path / "record.jsonl"
    return [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()] if log.exists() else []


def _windows_odbc_lab(tmp_path, functions, body, env):
    shell = shutil.which("powershell") or shutil.which("pwsh")
    if os.name != "nt" and not shell:
        pytest.skip("Requires PowerShell to exercise the Windows ODBC lab runner")
    assert shell, "The Windows ODBC lab runner requires PowerShell"
    # Load just these functions: the full lab script registers drivers and needs SQL Server.
    load = r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
foreach ($name in @($env:FUNCTIONS -split ',' | Where-Object { $_ })) {
    $fn = $ast.Find({ param($n)
        $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name
    }, $true)
    . ([scriptblock]::Create($fn.Extent.Text))
}
"""
    env = {**env, "RUNNER": str(_ODBC_LAB / "run-benchmarks.ps1"), "FUNCTIONS": ",".join(functions)}
    return subprocess.run([shell, "-NoProfile", "-NonInteractive", "-Command", load + body],
                          cwd=tmp_path, env=env, capture_output=True, text=True, timeout=60)


def _driver_trees(tmp_path):
    # The baseline checkout carries an older pin; both builds must use the candidate's.
    for tree, channel in (("candidate", "1.99"), ("baseline", "1.95")):
        (tmp_path / tree).mkdir()
        (tmp_path / tree / "rust-toolchain.toml").write_text(f'[toolchain]\nchannel = "{channel}"\n', encoding="utf-8")


_ACTIVE_TOOLCHAINS = {
    # `rustup show active-toolchain` output and exit status; None: rustup is not on PATH.
    "pinned": ("1.99-{host} (overridden by '{root}/rust-toolchain.toml')", 0),
    "other": ("stable-{host} (overridden by environment variable RUSTUP_TOOLCHAIN)", 0),
    "patch-override": ("1.99.1-{host} (overridden by environment variable RUSTUP_TOOLCHAIN)", 0),
    # rust-lang/rustup#4836: rustup stops auto-installing the pinned toolchain.
    "not-installed": (None, 1),
    "no-rustup": (None, None),
}


@pytest.mark.parametrize("case", list(_ACTIVE_TOOLCHAINS))
def test_linux_odbc_lab_builds_both_drivers_with_the_pinned_toolchain(run_script, tmp_path, case):
    _driver_trees(tmp_path)
    active, status = _ACTIVE_TOOLCHAINS[case]
    rustup = "" if status is None else "rustup() {\n  [ \"$*\" = 'show active-toolchain' ] || return 97\n" + (
        f"  echo \"{active.format(host='x86_64-unknown-linux-gnu', root='$PWD')}\"\n}}\n" if active else
        "  echo \"error: toolchain '1.99-x86_64-unknown-linux-gnu' is not installed\" >&2\n  return 1\n}\n")
    result, commands = run_script(_shell_functions("resolve_active_rust_toolchain", "build_driver") + rustup + r"""
set -euo pipefail
root="$PWD"
cargo() {
  printf 'cargo\t%s\t%s\t%s' "${PWD##*/}" "${RUSTUP_TOOLCHAIN-unset}" "${CARGO_TARGET_DIR##*/}" >> "$root/commands.log"
  printf '\t%s' "$@" >> "$root/commands.log"
  printf '\n' >> "$root/commands.log"
}
if ! declare -F rustup >/dev/null; then
  path=
  IFS=:
  for dir in $PATH; do [ -e "$dir/rustup" ] || [ -e "$dir/rustup.exe" ] || path="$path${path:+:}$dir"; done
  unset IFS
  PATH="$path"
fi
export RUSTUP_TOOLCHAIN=outer
toolchain="$(resolve_active_rust_toolchain candidate)"
for tree in candidate baseline; do build_driver "$tree" "$root/$tree-target" "$tree" "$toolchain"; done
printf 'toolchain=%s restored=%s\n' "$toolchain" "$RUSTUP_TOOLCHAIN"
""")
    if case != "pinned":
        assert result.returncode != 0 and commands == [], result.stdout + result.stderr
        assert "is not rust-toolchain.toml channel '1.99'" in result.stderr
        return
    assert result.returncode == 0, result.stdout + result.stderr
    pinned = "1.99-x86_64-unknown-linux-gnu"
    assert result.stdout.splitlines()[-1] == f"toolchain={pinned} restored=outer"
    assert commands == [
        ["cargo", tree, pinned, f"{tree}-target", "build", "--manifest-path", "mssql-odbc/Cargo.toml", "--release"]
        for tree in ("candidate", "baseline")
    ]


@pytest.mark.parametrize("case", list(_ACTIVE_TOOLCHAINS))
def test_windows_odbc_lab_builds_both_drivers_with_the_pinned_toolchain(tmp_path, case):
    _driver_trees(tmp_path)
    active, status = _ACTIVE_TOOLCHAINS[case]
    roles = ("cargo",) if status is None else ("cargo", "rustup")
    _, _, env = _recorded_commands(tmp_path, *roles)
    if active:
        env["RUSTUP_STDOUT"] = active.format(host="x86_64-pc-windows-msvc", root=tmp_path / "candidate") + "\n"
    env["RUSTUP_EXIT"] = str(status or 0)
    result = _windows_odbc_lab(tmp_path, ["Invoke-Native", "Resolve-ActiveRustToolchain", "Build-Driver"], r"""
$env:RUSTUP_TOOLCHAIN = 'outer'
$env:CARGO_TARGET_DIR = 'outer-target'
$toolchain = Resolve-ActiveRustToolchain -SourceRoot 'candidate'
foreach ($tree in 'candidate', 'baseline') {
    Build-Driver -SourceRoot $tree -TargetDir "$tree-target" -Label $tree -Toolchain $toolchain
}
"toolchain=$toolchain restored=$env:RUSTUP_TOOLCHAIN|$env:CARGO_TARGET_DIR"
""", env)
    builds = [record for record in _records(tmp_path) if record["role"] == "cargo"]
    if case != "pinned":
        assert result.returncode != 0 and builds == [], result.stdout + result.stderr
        if case != "not-installed":
            assert "is not rust-toolchain.toml channel '1.99'" in result.stderr, result.stderr
        return
    assert result.returncode == 0, result.stdout + result.stderr
    pinned = "1.99-x86_64-pc-windows-msvc"
    assert result.stdout.splitlines()[-1] == f"toolchain={pinned} restored=outer|outer-target"
    assert builds == [
        {"role": "cargo", "cwd": tree, "args": ["build", "--manifest-path", "mssql-odbc\\Cargo.toml", "--release"],
         "env": {"CARGO_TARGET_DIR": f"{tree}-target", "RUSTUP_TOOLCHAIN": pinned}}
        for tree in ("candidate", "baseline")
    ]


@pytest.mark.parametrize("runner, resolved, build, record", [
    ("run-benchmarks.sh", 'DRIVER_TOOLCHAIN="$(resolve_active_rust_toolchain "$REPO_ROOT")"',
     r'build_driver "\$\w+" "\$\w+" "(candidate|baseline)" "\$DRIVER_TOOLCHAIN"',
     'echo "driver_toolchain=$DRIVER_TOOLCHAIN"'),
    ("run-benchmarks.ps1", "$DriverToolchain = Resolve-ActiveRustToolchain -SourceRoot $RepoRoot",
     r"Build-Driver -SourceRoot \$\w+ -TargetDir \$\w+ -Label '(candidate|baseline)' -Toolchain \$DriverToolchain",
     '"driver_toolchain=$DriverToolchain",'),
])
def test_odbc_lab_records_the_pinned_toolchain_both_drivers_built_with(runner, resolved, build, record):
    lines = [line.strip() for line in (_ODBC_LAB / runner).read_text(encoding="utf-8").splitlines()]
    variable = resolved.split("=")[0]
    assert [line for line in lines if line.startswith(variable)] == [resolved]
    builds = [line for line in lines if re.match(r"(build_driver|Build-Driver) ", line)]
    assert [re.fullmatch(build, line) and re.fullmatch(build, line).group(1) for line in builds] == [
        "candidate", "baseline"]
    assert [line for line in lines if "driver_toolchain=" in line] == [record]


@pytest.mark.parametrize("runner, record", [
    ("run-benchmarks.sh", "uname -a"),
    ("run-benchmarks.ps1", "$WindowsVersion,"),
])
def test_odbc_lab_context_records_its_hosts_kernel(runner, record):
    text = (_ODBC_LAB / runner).read_text(encoding="utf-8")
    start = text.index("candidate_commit=")
    context = text[start:text.index("odbc-context.txt", start)]
    assert [line.strip() for line in context.splitlines()].count(record) == 1
    if runner.endswith(".ps1"):
        assert "$WindowsVersion = (Invoke-Native { cmd /c ver } | Out-String).Trim()" in text


def test_linux_odbc_lab_passes_leg_arguments_and_reads_knobs_in_base_10(run_script):
    result, commands = run_script(_shell_functions("read_positive_int", "run_leg") + r"""
set -euo pipefail
root="$PWD"
bench() {
  printf 'bench\t%s\t%s\t%s\t%s\t%s' "$ODBC_BENCH_DRIVER" "$ODBC_BENCH_SCENARIO" "$ODBC_BENCH_MARS" \
    "$ODBC_BENCH_WRITE_MODE" "$ODBC_BENCH_PACKET_SIZE_KEYWORD" >> "$root/commands.log"
  printf '\t%s' "$@" >> "$root/commands.log"
  printf '\n' >> "$root/commands.log"
}
taskset() { printf 'taskset\t%s\t%s\n' "$1" "$2" >> "$root/commands.log"; shift 2; "$@"; }
BASELINE_DRIVER_NAME="Perf Baseline"
BENCH_EXE=bench
REPETITIONS=3
BENCH_PREFIX=()
run_leg write "Perf Candidate" "out dir/candidate write.json"
BENCH_PREFIX=(taskset -c 16-31)
run_leg write "Perf Baseline" "out dir/baseline write.json"
run_leg narrow "ODBC Driver 18 for SQL Server" reference.json
for value in 08 12 0 x ''; do
  if read="$(read_positive_int ODBC_BENCH_REPETITIONS "$value" 1 2>/dev/null)"; then
    echo "accepted:$value:$read"
  else
    echo "rejected:$value"
  fi
done
""")
    assert result.returncode == 0, result.stdout + result.stderr
    outputs = ["--benchmark_repetitions=3", "--benchmark_out={}", "--benchmark_out_format=json"]
    leg = lambda driver, scenario, mars, write, out: [  # noqa: E731
        "bench", driver, scenario, mars, write, "PacketSize", *(arg.format(out) for arg in outputs)]
    assert commands == [
        leg("Perf Candidate", "write", "off", "parameter_array", "out dir/candidate write.json"),
        ["taskset", "-c", "16-31"],
        leg("Perf Baseline", "write", "legacy-default", "sequential", "out dir/baseline write.json"),
        ["taskset", "-c", "16-31"],
        leg("ODBC Driver 18 for SQL Server", "narrow", "off", "parameter_array", "reference.json"),
    ]
    assert [line for line in result.stdout.splitlines() if ":" in line and not line.startswith(">>>")] == [
        "accepted:08:8", "accepted:12:12", "rejected:0", "rejected:x", "rejected:"]


def test_windows_odbc_lab_passes_leg_and_comparator_arguments_intact(tmp_path):
    bin_dir, recorders, env = _recorded_commands(tmp_path, "bench")
    env.update(BENCH=str(bin_dir / ("bench.cmd" if os.name == "nt" else "bench")), PYTHON=sys.executable,
               COMPARE=str(recorders / "compare.py"), COMPARE_EXIT="2")
    result = _windows_odbc_lab(tmp_path, ["Invoke-Native", "Invoke-BenchmarkLeg", "Invoke-Comparator"], r"""
$script:BaselineDriverName = 'Perf Baseline'
$script:MicrosoftDriverName = 'ODBC Driver 18 for SQL Server'
$script:Repetitions = 3
$script:BenchExe = $env:BENCH
Invoke-BenchmarkLeg -Scenario 'write' -Driver 'Perf Candidate' -Output 'out dir\candidate write.json'
Invoke-BenchmarkLeg -Scenario 'write' -Driver 'Perf Baseline' -Output 'out dir\baseline write.json'
Invoke-BenchmarkLeg -Scenario 'narrow' -Driver 'ODBC Driver 18 for SQL Server' -Output 'reference.json'
$script:BenchPython = $env:PYTHON
$script:CompareScript = $env:COMPARE
$code = Invoke-Comparator -Arguments @('--output-dir', 'results with spaces', '--mars-scenario', 'a b')
"comparator=$code"
""", env)
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout.splitlines()[-1] == "comparator=2"
    records = _records(tmp_path)

    def leg(driver, scenario, mars, write, keyword, out):
        return {"role": "bench", "cwd": tmp_path.name, "args": [
            "--benchmark_repetitions=3", f"--benchmark_out={out}", "--benchmark_out_format=json"], "env": {
            "ODBC_BENCH_DRIVER": driver, "ODBC_BENCH_MARS": mars, "ODBC_BENCH_PACKET_SIZE_KEYWORD": keyword,
            "ODBC_BENCH_SCENARIO": scenario, "ODBC_BENCH_WRITE_MODE": write}}

    assert records[:3] == [
        leg("Perf Candidate", "write", "off", "parameter_array", "PacketSize", "out dir\\candidate write.json"),
        leg("Perf Baseline", "write", "legacy-default", "sequential", "PacketSize", "out dir\\baseline write.json"),
        leg("ODBC Driver 18 for SQL Server", "narrow", "off", "parameter_array", "Packet Size", "reference.json"),
    ]
    assert [(r["role"], r["args"]) for r in records[3:]] == [
        ("compare", ["--output-dir", "results with spaces", "--mars-scenario", "a b"])]


@pytest.mark.parametrize("settings, error", [
    ({}, "SQL_SERVER not set"),
    ({"ODBC_BENCH_REPETITIONS": "08"}, "SQL_SERVER not set"),
    ({"ODBC_BENCH_CANDIDATE_DRIVER": "Same", "ODBC_BENCH_BASELINE_DRIVER": "Same"}, "aliases must differ"),
    ({"ODBC_BENCH_BASELINE_DRIVER": "perf/baseline"}, "Invalid benchmark driver alias 'perf/baseline'"),
    ({"ODBC_BENCH_BASELINE_DRIVER": "perf\\baseline"}, "Invalid benchmark driver alias 'perf\\baseline'"),
    ({"ODBC_BENCH_CANDIDATE_DRIVER": "ODBC Driver 18 for SQL Server"}, "Invalid benchmark driver alias"),
    ({"ODBC_BENCH_CANDIDATE_DRIVER": "ODBC Drivers"}, "Invalid benchmark driver alias 'ODBC Drivers'"),
    ({"ODBC_BENCH_REPETITIONS": "0"}, "ODBC_BENCH_REPETITIONS must be a positive integer"),
    ({"ODBC_BENCH_CONFIRM_RUNS": "4", "ODBC_BENCH_CONFIRM_QUORUM": "5"}, "must not exceed ODBC_BENCH_CONFIRM_RUNS"),
    ({"ODBC_BENCH_REGRESSION_RATIO": "1,05"}, "ODBC_BENCH_REGRESSION_RATIO must be a number greater than 1"),
])
def test_windows_odbc_lab_checks_aliases_and_knobs_before_any_work(tmp_path, settings, error):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ODBC_BENCH_", "SQL_SERVER", "SQL_PASSWORD"))}
    result = _windows_odbc_lab(tmp_path, [], "& ([scriptblock]::Create([IO.File]::ReadAllText($env:RUNNER)))",
                               {**env, **settings})
    assert result.returncode != 0 and error in result.stderr, result.stdout + result.stderr
    assert not any(tmp_path.iterdir())


@pytest.mark.skipif(os.name != "nt", reason="needs the Windows registry and a DLL with a version resource")
@pytest.mark.parametrize("harness, host_view, version, found", [
    ("driver", False, "pinned", True),
    ("driver", False, "other", False),
    ("deleted driver", False, "pinned", False),
    ("none", True, "pinned", False),
])
def test_windows_odbc_lab_compares_the_microsoft_driver_the_harness_loads(tmp_path, harness, host_view, version,
                                                                          found):
    # A scratch HKCU key stands in for the host's view of ODBCINST.INI and the stub for the x64 harness's;
    # Windows's sqlsrv32.dll, which has a version resource, stands in for the driver.
    root = f"HKCU:\\Software\\mssql-rs-tests\\{os.urandom(8).hex()}"
    result = _windows_odbc_lab(tmp_path, ["Find-MicrosoftReference"], r"""
$script:MicrosoftDriverName = 'ODBC Driver 18 for SQL Server'
$script:OdbcInstRoot = "$env:ROOT\ODBCINST.INI"
$dll = Join-Path $env:WINDIR 'System32\sqlsrv32.dll'
$info = (Get-Item -LiteralPath $dll).VersionInfo
$pinned = [version]::new($info.ProductMajorPart, $info.ProductMinorPart, $info.ProductBuildPart, $info.ProductPrivatePart)
$harness = @{ 'driver' = $dll; 'deleted driver' = (Join-Path $env:SCRATCH 'msodbcsql18.dll'); 'none' = $null }[$env:HARNESS]
function Get-OdbcDriverPath {
    param($Name)
    if ($Name -ne $script:MicrosoftDriverName) { throw "looked up '$Name'" }
    $harness
}
try {
    if ($env:HOST_VIEW -eq '1') {
        $key = New-Item -Path "$script:OdbcInstRoot\$script:MicrosoftDriverName" -Force
        Set-ItemProperty -LiteralPath $key.PSPath -Name Driver -Value $dll
    }
    $version = if ($env:VERSION -eq 'pinned') { $pinned } else { [version]'18.6.2.1' }
    "FOUND:$(Find-MicrosoftReference -Version $version)"
    "DLL:$dll"
} finally {
    if (Test-Path -LiteralPath $env:ROOT) { Remove-Item -LiteralPath $env:ROOT -Recurse -Force }
}
""", {**os.environ, "ROOT": root, "HARNESS": harness, "HOST_VIEW": "1" if host_view else "0", "VERSION": version,
      "SCRATCH": str(tmp_path)})
    assert result.returncode == 0, result.stdout + result.stderr
    lines = dict(line.split(":", 1) for line in result.stdout.splitlines() if line.startswith(("FOUND:", "DLL:")))
    assert lines["FOUND"] == (lines["DLL"] if found else ""), result.stdout


def _yaml_step(node, display_name):
    if isinstance(node, dict):
        if node.get("displayName") == display_name:
            return node
        node = list(node.values())
    for value in node if isinstance(node, list) else []:
        if found := _yaml_step(value, display_name):
            return found
    return None


_LAB_COMPARISON = {"benchmarks": [{"name": "fetch/a", "regression": False}],
                   "mars": {"benchmarks": [{"name": "mars/b", "regression": False}]}}


@pytest.mark.parametrize("host", ["linux", "windows"])
@pytest.mark.parametrize("change, error", [
    ({}, None),
    ({"benchmarks": [{"name": "fetch/a", "regression": True}]}, "fetch/a"),
    ({"mars": {"benchmarks": [{"name": "mars/b", "regression": True}]}}, "mars/b"),
    ({"benchmarks": []}, "historical or MARS benchmark results"),
    ({"mars": {"benchmarks": []}}, "historical or MARS benchmark results"),
    ({"mars": {"benchmarks": [{"name": "mars/b", "regression": "false"}]}}, "nvalid benchmark verdict"),
])
def test_odbc_lab_gate_needs_both_comparisons_and_fails_on_any_regression(tmp_path, host, change, error):
    pipeline = yaml.safe_load((_ROOT / f".pipeline/odbc-perf-baseline-{host}-pipeline.yml").read_text(encoding="utf-8"))
    step = _yaml_step(pipeline, "Enforce ODBC regression gate")
    (tmp_path / "results").mkdir()
    (tmp_path / "results" / "comparison.json").write_text(json.dumps({**_LAB_COMPARISON, **change}), encoding="utf-8")
    if host == "linux":
        body = re.search(r"<<'PY'\n(.*?)\nPY\n", step["bash"], re.S).group(1)
        command = [sys.executable, "-c", body.replace("$(Build.ArtifactStagingDirectory)", tmp_path.as_posix())]
    else:
        shell = shutil.which("pwsh") or shutil.which("powershell")
        if os.name != "nt" or not shell:
            pytest.skip("The Windows ODBC lab gate runs in PowerShell on Windows")
        command = [shell, "-NoProfile", "-NonInteractive", "-Command",
                   step["pwsh"].replace("$(Build.ArtifactStagingDirectory)", str(tmp_path))]
    result = subprocess.run(command, capture_output=True, text=True, timeout=60)
    if error is None:
        assert result.returncode == 0, result.stdout + result.stderr
    else:
        assert result.returncode != 0 and error in result.stdout + result.stderr, result.stdout + result.stderr


def test_fixture_inputs_survive_launcher_environment_loss(run_script, tmp_path, monkeypatch):
    original_run = subprocess.run

    def drop_inputs(*args, **kwargs):
        kwargs["env"] = {
            key: value for key, value in os.environ.items()
            if not key.startswith(("BUILD_", "PR_", "MANUAL_", "MOCK_"))
        }
        return original_run(*args, **kwargs)

    monkeypatch.setattr(subprocess, "run", drop_inputs)
    payload = "'\n$(touch injected); `touch injected`\r\n"
    result, _ = run_script(
        'set -eu\nprintf "%s" "$MANUAL_BASELINE_REF" > input.txt\n'
        'test "$BUILD_REASON" = Manual\ntest "$MOCK_FETCH_STATUS" = 7\n',
        MANUAL_BASELINE_REF=payload, MOCK_FETCH_STATUS="7",
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert (tmp_path / "input.txt").read_bytes() == payload.encode("utf-8")


def test_checkout_and_fetch_precede_repository_execution(steps):
    assert steps[0] == {
        "checkout": "self", "fetchDepth": 0, "persistCredentials": False,
    }
    resolve = named(steps, "Resolve and fetch benchmark refs")
    assert steps[1] is resolve
    assert resolve.get("condition", "succeeded()") == "succeeded()"
    assert not resolve.get("continueOnError", False)
    assert resolve["env"] == {
        "BUILD_REASON": "$(Build.Reason)",
        "PR_TARGET_REF": "$(System.PullRequest.TargetBranch)",
        "MANUAL_BASELINE_REF": "${{ parameters.baselineBranch }}",
    }
    for step in steps:
        script = step.get("script", "")
        assert "${{" not in script
        for macro in ("Build.Reason", "System.PullRequest.TargetBranch", "BASELINE_BRANCH", "BASELINE_SHA", "PR_SHA"):
            assert f"$({macro})" not in script
        if step is not resolve:
            assert "git fetch" not in script


@pytest.mark.parametrize("required", ["0", "1"])
def test_missing_bash_policy(tmp_path, monkeypatch, required):
    monkeypatch.setitem(run_script.__wrapped__.__globals__, "_BASH", None)
    monkeypatch.setenv("REQUIRE_BASH_TESTS", required)
    expected = pytest.fail.Exception if required == "1" else pytest.skip.Exception
    with pytest.raises((pytest.fail.Exception, pytest.skip.Exception),
                       match="Bash is required") as raised:
        run_script.__wrapped__(tmp_path)
    assert isinstance(raised.value, expected)


@pytest.mark.parametrize(
    ("reason", "pr_ref", "manual_ref", "expected"),
    [
        ("PullRequest", "refs/heads/main", "$(touch injected)", "main"),
        ("PullRequest", "refs/heads/release/1.0", "ignored", "release/1.0"),
        ("PullRequest", "main", "ignored", "main"),
        ("Manual", "$(touch injected)", "main", "main"),
        ("Manual", "", "feature/benchmark-fix", "feature/benchmark-fix"),
        ("Manual", "", "_benchmark", "_benchmark"),
        ("Manual", "", "refs/heads/main", "refs/heads/main"),
        ("Manual", "", "v1.2.3", "v1.2.3"),
        ("Manual", "", "refs/tags/v1.2.3", "refs/tags/v1.2.3"),
        ("Manual", "", _BASELINE_SHA, _BASELINE_SHA),
    ],
)
def test_supported_baselines(steps, run_script, reason, pr_ref, manual_ref, expected):
    result, commands = run_script(
        named(steps, "Resolve and fetch benchmark refs")["script"],
        BUILD_REASON=reason, PR_TARGET_REF=pr_ref, MANUAL_BASELINE_REF=manual_ref,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert commands == [
        ["git", "check-ref-format", "--allow-onelevel", expected],
        ["git", "rev-parse", "--verify", "HEAD^{commit}"],
        ["git", "fetch", "--no-tags", "--", _PUBLIC_URL, expected],
        ["prompt", "0"],
        ["git", "rev-parse", "--verify", "FETCH_HEAD^{commit}"],
    ]
    for name, value in (
        ("PR_SHA", _PR_SHA), ("BASELINE_BRANCH", expected), ("BASELINE_SHA", _BASELINE_SHA),
    ):
        assert f"##vso[task.setvariable variable={name};isReadOnly=true]{value}" in result.stdout


@pytest.mark.parametrize("reason", ["Manual", "PullRequest"])
@pytest.mark.parametrize(
    "ref",
    [
        "", "-main", "--upload-pack=touch injected", "main:refs/heads/other",
        "+refs/heads/main", "^refs/heads/main", "main~1", "HEAD^{commit}", "@{-1}",
        "main..other", "refs/heads/bad.lock", "refs//heads/main", "main/", "main.",
        ".hidden", "main other", "main\tother", "main\n##vso[task.setvariable variable=X]bad",
        "main\rdata", 'main"; touch injected; #', "$(touch injected)", "`touch injected`",
        "main;touch injected", "main|touch injected", "main&touch injected",
        "refs/heads/*", "https://example.invalid/repo", "main\\other",
        "main%0Ainjected", "refs/heads/--upload-pack=touch injected",
    ],
)
def test_invalid_baselines_fail_before_fetch_or_logging(steps, run_script, reason, ref):
    result, commands = run_script(
        named(steps, "Resolve and fetch benchmark refs")["script"],
        BUILD_REASON=reason, PR_TARGET_REF=ref, MANUAL_BASELINE_REF=ref,
    )
    assert result.returncode != 0
    assert "Invalid benchmark baseline ref" in result.stdout
    assert "task.setvariable" not in result.stdout
    assert "Baseline branch:" not in result.stdout
    assert all(command[:2] == ["git", "check-ref-format"] for command in commands)


def test_failed_fetch_does_not_use_stale_fetch_head(steps, run_script):
    result, commands = run_script(
        named(steps, "Resolve and fetch benchmark refs")["script"], MOCK_FETCH_STATUS="1",
    )
    assert result.returncode != 0
    assert "task.setvariable" not in result.stdout
    assert ["git", "rev-parse", "--verify", "FETCH_HEAD^{commit}"] not in commands


@pytest.mark.parametrize("variable", ["MOCK_PR_SHA", "MOCK_BASELINE_SHA"])
def test_invalid_resolved_commit_is_not_published(steps, run_script, variable):
    result, _ = run_script(
        named(steps, "Resolve and fetch benchmark refs")["script"],
        **{variable: "bad\n##vso[task.setvariable variable=X]bad"},
    )
    assert result.returncode != 0
    assert "Invalid benchmark commit SHA" in result.stdout
    assert "task.setvariable" not in result.stdout


@pytest.mark.parametrize(
    ("display_name", "variable", "sha", "baseline"),
    [
        ("Baseline benchmarks ($(BASELINE_BRANCH))", "BASELINE_SHA", _BASELINE_SHA, "base"),
        ("PR benchmarks", "PR_SHA", _PR_SHA, "pr"),
    ],
)
def test_benchmarks_checkout_pinned_commits(steps, run_script, display_name, variable, sha, baseline):
    step = named(steps, display_name)
    assert step["env"][variable] == f"$({variable})"
    result, commands = run_script(step["script"], **{variable: sha})
    assert result.returncode == 0, result.stdout + result.stderr
    assert commands == [
        ["git", "checkout", "--detach", sha],
        ["cargo", "bench", "--package", "mssql-tds", "--bench", "perf", "--", "--save-baseline", baseline],
    ]
    assert "critcmp base pr" in named(steps, "Compare results")["script"]
    publish = named(steps, "Publish benchmark results")
    assert publish["inputs"]["artifactName"] == "benchmark-results"


@pytest.mark.parametrize(
    "display_name", ["Baseline benchmarks ($(BASELINE_BRANCH))", "PR benchmarks"],
)
def test_failed_checkout_does_not_run_benchmarks(steps, run_script, display_name):
    result, commands = run_script(
        named(steps, display_name)["script"], MOCK_CHECKOUT_STATUS="1",
        PR_SHA=_PR_SHA, BASELINE_SHA=_BASELINE_SHA,
    )
    assert result.returncode != 0
    assert len(commands) == 1
    assert commands[0][:3] == ["git", "checkout", "--detach"]


def test_baseline_benchmarks_discard_stale_samples_in_a_reused_workspace(steps, run_script, tmp_path):
    stale = tmp_path / "target" / "criterion" / "perf" / "base" / "estimates.json"
    stale.parent.mkdir(parents=True)
    stale.write_text("{}", encoding="utf-8")
    result, _ = run_script(
        named(steps, "Baseline benchmarks ($(BASELINE_BRANCH))")["script"], BASELINE_SHA=_BASELINE_SHA,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert (tmp_path / "target" / "criterion").is_dir()
    assert not stale.exists()


def test_benchmark_tests_run_in_shared_validation():
    stages = yaml.safe_load(
        (_ROOT / ".pipeline" / "templates" / "validation-stages.yml").read_text(encoding="utf-8")
    )["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    windows = next(job for job in build["jobs"] if job.get("job") == "Build_Windows")
    step = named(windows["steps"], "Unit test packaging scripts and pipeline configuration")
    command = next(line for line in step["pwsh"].splitlines() if "python -m pytest" in line)
    assert "scripts/test_benchmark_pipeline.py" in command.split()
    assert step.get("condition", "succeeded()") == "succeeded()"
    assert not step.get("continueOnError", False)

    linux = next(job for job in build["jobs"] if job.get("job") == "Build_Linux")
    step = named(linux["steps"], "Test benchmark pipeline scripts")
    assert "set -euo pipefail" in step["bash"]
    assert "command -v bash" in step["bash"]
    assert "command -v git" in step["bash"]
    assert "-m pytest scripts/test_benchmark_pipeline.py -q -rs" in step["bash"]
    assert step["env"]["REQUIRE_BASH_TESTS"] == "1"
    assert step.get("condition", "succeeded()") == "succeeded()"
    assert not step.get("continueOnError", False)
