# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Regression tests for validation pipeline builds, tests, and artifacts."""

import fnmatch
import importlib.util
import json
import os
import posixpath
import re
import shlex
import shutil
import subprocess
import sys
import time
import tomllib
import xml.etree.ElementTree as ET
from collections import Counter
from pathlib import Path
from types import SimpleNamespace

import pytest
import yaml

_ROOT = Path(__file__).parents[1]
_TEMPLATES = _ROOT / ".pipeline" / "templates"
_NON_PR = "and(succeeded(), ne(variables['Build.Reason'], 'PullRequest'))"
_PR = "and(succeeded(), eq(variables['Build.Reason'], 'PullRequest'))"
_BASH = shutil.which("bash")
_VERIFY = _ROOT / ".pipeline" / "scripts" / "verify-mssql-python.py"
_SPEC = importlib.util.spec_from_file_location("verify_mssql_python", _VERIFY)
assert _SPEC and _SPEC.loader
verify_python = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(verify_python)


def load_template(name):
    return yaml.safe_load((_TEMPLATES / name).read_text(encoding="utf-8"))


@pytest.mark.parametrize(
    ("pipeline", "build", "producers", "consumers"),
    [
        (
            "templates/validation-stages.yml",
            "Build",
            {
                "Build_Linux": ("Odbc_Linux_x64", "Odbc_Musl_x64", "Odbc_glibc228_x64"),
                "Build_Linux_ARM": (
                    "Odbc_Linux_arm64", "Odbc_Musl_arm64", "Odbc_glibc228_arm64",
                ),
            },
            {
                "Test_alpine": ("Odbc_Musl_x64",),
                "Test_alpine_arm64": ("Odbc_Musl_arm64",) * 2,
                "Test_amd64": ("Odbc_Linux_x64", "Odbc_glibc228_x64"),
                "Test_arm64": ("Odbc_Linux_arm64", "Odbc_glibc228_arm64") * 2,
            },
        ),
        (
            "odbc-stress-pipeline.yml",
            "Build_Linux_Drops",
            {"Build_Odbc_Linux": ("Odbc_Linux_x64", "Odbc_Musl_x64")},
            {"Stress_Linux": ("Odbc_Linux_x64", "Odbc_Musl_x64")},
        ),
    ],
)
def test_linux_odbc_consumers_select_exact_producer_outputs(pipeline, build, producers, consumers):
    def calls(node, templates):
        if isinstance(node, dict):
            if Path(node.get("template", "")).name in templates:
                yield node["parameters"]["artifactName"]
            for value in node.values():
                yield from calls(value, templates)
        elif isinstance(node, list):
            for value in node:
                yield from calls(value, templates)

    stages = {
        stage["stage"]: stage
        for stage in load_template(f"../{pipeline}")["stages"]
        if "stage" in stage
    }
    jobs = {job["job"]: job for job in stages[build]["jobs"] if "job" in job}
    publish_templates = {
        "build-odbc-template.yml", "build-odbc-alpine-template.yml",
        "build-odbc-glibc228-template.yml",
    }
    for job, artifacts in producers.items():
        assert tuple(calls(jobs[job], publish_templates)) == artifacts

    source = {artifact: job for job, artifacts in producers.items() for artifact in artifacts}
    for stage, artifacts in consumers.items():
        dependencies = stages[stage]["dependsOn"]
        assert build in ([dependencies] if isinstance(dependencies, str) else dependencies)
        assert Counter(calls(stages[stage]["jobs"], {
            "test-matrix-odbc-template.yml", "test-matrix-odbc-template-arm64.yml",
        })) == Counter(
            f"$[ stageDependencies.{build}.{source[artifact]}"
            f".outputs['odbcArtifact_{artifact}.artifactName'] ]"
            for artifact in artifacts
        )


def test_linux_odbc_publishers_share_attempt_scoped_output():
    for name in (
        "build-odbc-template.yml", "build-odbc-alpine-template.yml",
        "build-odbc-glibc228-template.yml",
    ):
        _, publish = load_template(name)["steps"]
        assert publish == {"${{ if eq(parameters.publishArtifacts, true) }}": [{
            "template": "publish-odbc-drop-template.yml",
            "parameters": {"artifactName": "${{ parameters.artifactName }}"},
        }]}

    output, publish = load_template("publish-odbc-drop-template.yml")["steps"]
    assert output["name"] == "odbcArtifact_${{ parameters.artifactName }}"
    assert output["bash"].splitlines() == [
        "set -euo pipefail",
        'echo "##vso[task.setvariable variable=artifactName;isOutput=true]'
        '${{ parameters.artifactName }}_$(System.StageAttempt)_$(System.JobAttempt)"',
    ]
    assert output["condition"] == publish["condition"] == _NON_PR
    assert publish["task"] == "PublishPipelineArtifact@1"
    assert publish["inputs"]["artifact"] == "$(odbcArtifact_${{ parameters.artifactName }}.artifactName)"


def test_linux_odbc_matrix_jobs_validate_before_downloading_exact_output():
    x64, = load_template("test-matrix-odbc-template.yml")["jobs"]
    shared, per_job = load_template("test-matrix-odbc-template-arm64.yml")["jobs"]
    shared_job = next(job for job in next(iter(shared.values())) if "job" in job)
    each_target, = next(iter(per_job.values()))
    per_job_test = next(job for job in next(iter(each_target.values())) if "job" in job)

    for job in (x64, shared_job, per_job_test):
        assert job["variables"]["odbcArtifactName"] == "${{ parameters.artifactName }}"
        assert {"template": "download-odbc-drop-template.yml"} in job["steps"]

    guard, download = load_template("download-odbc-drop-template.yml")["steps"]
    assert guard["env"] == {"ODBC_ARTIFACT_NAME": "$(odbcArtifactName)"}
    assert download["task"] == "DownloadPipelineArtifact@2"
    assert download["inputs"] == {
        "buildType": "current",
        "artifactName": "$(odbcArtifactName)",
        "targetPath": "$(Pipeline.Workspace)/odbc-drop",
    }
    assert "condition" not in download


@pytest.mark.skipif(_BASH is None, reason="needs Bash")
@pytest.mark.parametrize(("name", "exit_code"), [
    ("Odbc_Linux_x64_1_1", 0),
    ("Odbc_Musl_arm64_2_2", 0),
    ("Odbc_glibc228_x64_23_4", 0),
    ("", 1),
    ("$(odbcArtifactName)", 1),
    ("Odbc_Linux_x64", 1),
    ("Odbc_Linux_arm64_2", 1),
    ("Odbc_Musl_arm64_2_2_extra", 1),
])
def test_linux_odbc_download_rejects_missing_or_malformed_artifact(name, exit_code):
    guard, _ = load_template("download-odbc-drop-template.yml")["steps"]
    result = subprocess.run(
        [_BASH, "-c", guard["bash"]],
        env=dict(os.environ, ODBC_ARTIFACT_NAME=name),
        capture_output=True, text=True, timeout=10,
    )
    assert result.returncode == exit_code, (result.stdout, result.stderr)
    if exit_code:
        assert f"Invalid or missing ODBC artifact name: '{name}'" in result.stdout


def test_python_wheel_artifacts_are_attempt_scoped_and_exported():
    template = load_template("build-python-wheels-template.yml")
    publish_steps = next(
        step["${{ if eq(parameters.publishArtifacts, true) }}"]
        for step in template["steps"]
        if "${{ if eq(parameters.publishArtifacts, true) }}" in step
    )
    publish = next(
        step for step in publish_steps
        if step.get("task") == "PublishPipelineArtifact@1"
    )
    artifact = (
        "wheels_${{ parameters.osType }}_${{ parameters.architecture }}"
        "_$(System.StageAttempt)_$(System.JobAttempt)"
    )
    assert publish["inputs"]["artifact"] == artifact

    expected_steps = (
        (
            "${{ if eq(parameters.osType, 'Windows') }}",
            "pwsh",
            "wheelArtifact_${{ parameters.osType }}_${{ parameters.architecture }}",
            [
                f'$artifactName = "{artifact}"',
                'Write-Host "##vso[task.setvariable '
                'variable=artifactName;isOutput=true]$artifactName"',
            ],
        ),
        (
            "${{ if ne(parameters.osType, 'Windows') }}",
            "bash",
            "wheelArtifact_${{ parameters.osType }}_${{ parameters.architecture }}",
            [
                "set -euo pipefail",
                f'artifact_name="{artifact}"',
                'echo "##vso[task.setvariable '
                'variable=artifactName;isOutput=true]${artifact_name}"',
            ],
        ),
    )
    for condition, shell, name, expected_lines in expected_steps:
        output = next(step[condition][0] for step in publish_steps if condition in step)
        assert output["name"] == name
        assert output[shell].splitlines() == expected_lines


def test_private_link_consumes_the_exact_wheel_artifact_job_output():
    template = load_template("private-link-smoke-template.yml")
    parameters = {item["name"] for item in template["parameters"]}
    # Producer-selecting knobs would be unused unless the guard below follows them.
    assert not parameters & {"wheelArtifact", "wheelProducerJob", "wheelArtifactStep"}
    assert "${{ parameters." not in json.dumps(template["jobs"][0]["variables"])

    job = template["jobs"][0]
    match = re.fullmatch(
        r"\$\[ stageDependencies\.Build\.(\w+)\.outputs\['wheelArtifact_(\w+?)_(\w+)\.artifactName'\] \]",
        job["variables"]["wheelArtifactName"],
    )
    assert match, job["variables"]["wheelArtifactName"]
    producer_job, os_type, architecture = match.groups()
    assert (producer_job, os_type, architecture) == ("Build_Linux", "Linux", "x64")

    names = [step.get("displayName") for step in job["steps"]]
    guard = job["steps"][names.index("Validate wheel artifact name")]
    download = job["steps"][names.index("Download wheel artifact")]
    assert names.index("Validate wheel artifact name") < names.index("Download wheel artifact")
    assert guard["env"]["WHEEL_ARTIFACT_NAME"] == "$(wheelArtifactName)"
    assert f'=~ ^wheels_{os_type}_{architecture}_[0-9]+_[0-9]+$ ]]' in guard["bash"]
    assert download["inputs"]["artifact"] == "$(wheelArtifactName)"
    assert download["inputs"]["path"] == "$(Pipeline.Workspace)/artifacts/wheels"

    build = next(step for step in job["steps"] if step.get("task") == "AzureCLI@2")
    assert "$(Pipeline.Workspace)/artifacts/wheels/${{ parameters.wheelPattern }}" in (
        build["inputs"]["inlineScript"]
    )

    stages = load_template("validation-stages.yml")["stages"]
    build_stage = next(stage for stage in stages if stage.get("stage") == "Build")
    build_linux = next(job for job in build_stage["jobs"] if job.get("job") == producer_job)

    def template_steps(node):
        if isinstance(node, list):
            for item in node:
                yield from template_steps(item)
        elif isinstance(node, dict):
            if node.get("template") == "build-python-wheels-template.yml":
                yield node
            for value in node.values():
                yield from template_steps(value)

    wheel_templates = list(template_steps(build_linux["steps"]))
    assert any(
        step.get("parameters", {}).get("osType") == os_type
        and step.get("parameters", {}).get("architecture") == architecture
        for step in wheel_templates
    )

    def find_stage(node, name):
        if isinstance(node, list):
            for item in node:
                if found := find_stage(item, name):
                    return found
        elif isinstance(node, dict):
            if node.get("stage") == name:
                return node
            for value in node.values():
                if found := find_stage(value, name):
                    return found
        return None

    private_link = find_stage(stages, "PrivateLink_Smoke")
    assert private_link is not None
    assert "Build" in private_link["dependsOn"]


@pytest.mark.skipif(_BASH is None, reason="needs Bash")
@pytest.mark.parametrize(
    ("artifact_name", "expected_exit"),
    [
        ("wheels_Linux_x64_1_1", 0),
        ("wheels_Linux_x64_23_4", 0),
        ("", 1),
        ("wheels_Linux_x64", 1),
        ("wheels_Linux_x64_1", 1),
        ("wheels_Windows_x64_1_1", 1),
        ("wheels_Linux_x64_one_1", 1),
        ("wheels_Linux_x64_1_1_extra", 1),
    ],
)
def test_private_link_wheel_artifact_guard(artifact_name, expected_exit):
    template = load_template("private-link-smoke-template.yml")
    guard = next(
        step
        for step in template["jobs"][0]["steps"]
        if step.get("displayName") == "Validate wheel artifact name"
    )
    env = os.environ.copy()
    env["WHEEL_ARTIFACT_NAME"] = artifact_name
    result = subprocess.run(
        [_BASH, "-c", guard["bash"]],
        cwd=_ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == expected_exit, result.stdout + result.stderr
    if expected_exit:
        assert "Invalid or missing wheel artifact name" in result.stdout


def test_shared_validation_has_no_branch_specific_jobs():
    pipeline = yaml.safe_load(
        (_ROOT / ".pipeline" / "validation-pipeline.yml").read_text(encoding="utf-8")
    )
    assert len(pipeline["stages"]) == 1
    assert pipeline["stages"][0]["template"] == "templates/validation-stages.yml"
    fuzz = yaml.safe_load(
        (_ROOT / ".pipeline" / "fuzz-pipeline.yml").read_text(encoding="utf-8")
    )
    assert fuzz["extends"]["template"] == "validation-pipeline.yml"
    assert fuzz["extends"]["parameters"]["RunFuzz"] is True
    assert pipeline["stages"][0]["parameters"]["RunFuzz"] == "${{ parameters.RunFuzz }}"


@pytest.fixture
def stress_pipeline():
    return yaml.safe_load(
        (_ROOT / ".pipeline" / "odbc-stress-pipeline.yml").read_text(encoding="utf-8")
    )


_VARIABLE_REF = re.compile(r"^\$\{\{ variables\.(\w+) \}\}$")


def resolve_matrix(pipeline, matrix):
    """Expands compile-time ${{ variables.X }} references in matrix values."""
    def resolve(value):
        match = _VARIABLE_REF.match(value) if isinstance(value, str) else None
        return pipeline["variables"][match.group(1)] if match else value

    return {row: {key: resolve(value) for key, value in values.items()}
            for row, values in matrix.items()}


@pytest.fixture
def windows_stress_job(stress_pipeline):
    stage = next(
        stage for stage in stress_pipeline["stages"] if stage["stage"] == "Stress_Windows"
    )
    assert stage["dependsOn"] == []
    job = next(job for job in stage["jobs"] if job["job"] == "Stress_Windows")
    job["strategy"]["matrix"] = resolve_matrix(stress_pipeline, job["strategy"]["matrix"])
    return job


def test_stress_pipeline_runs_only_the_weekly_profile(stress_pipeline):
    schedules = stress_pipeline["schedules"]
    assert [s["displayName"] for s in schedules] == ["Weekly ODBC stress"]
    assert schedules[0]["cron"] == "0 2 * * 0"
    assert "profile" not in {p["name"] for p in stress_pipeline["parameters"]}
    variables = stress_pipeline["variables"]
    assert variables["odbcMtProfile"] == "weekly"
    assert variables["odbcMtJobTimeoutInMinutes"] == 360
    assert not any(key.startswith("${{") for key in variables)
    timeout = "${{ variables.odbcMtJobTimeoutInMinutes }}"
    windows = next(
        stage for stage in stress_pipeline["stages"] if stage["stage"] == "Stress_Windows"
    )
    execution = next(job for job in windows["jobs"] if job["job"] == "Stress_Windows")
    assert execution["timeoutInMinutes"] == timeout
    linux = next(
        stage for stage in stress_pipeline["stages"] if stage["stage"] == "Stress_Linux"
    )
    assert len(linux["jobs"]) == 2
    for job in linux["jobs"]:
        assert job["parameters"]["timeoutInMinutes"] == timeout
        assert len(job["parameters"]["matrix"]) == 4
    build = next(
        stage for stage in stress_pipeline["stages"] if stage["stage"] == "Build_Linux_Drops"
    )
    assert build["jobs"][0]["timeoutInMinutes"] == 90


def test_windows_stress_matrix_preserves_profiles_and_parity(windows_stress_job):
    matrix = windows_stress_job["strategy"]["matrix"]
    assert set(matrix) == {"Fetch", "Parameters", "Metadata", "Other"}
    assert {group["suiteGroup"] for group in matrix.values()} == set(matrix)
    assert "maxParallel" not in windows_stress_job["strategy"]
    # Matrix variables are not expanded in the job name; Azure appends the leg.
    assert "$(" not in windows_stress_job["displayName"]
    assert windows_stress_job["timeoutInMinutes"] == "${{ variables.odbcMtJobTimeoutInMinutes }}"
    step = next(step for step in windows_stress_job["steps"] if "pwsh" in step)
    command = step["pwsh"]
    assert "-CompareWithMsodbcsql" in command
    assert "-SkipBuild" in command
    assert "-MtProfile '$(odbcMtProfile)'" in command
    assert '-FilterTests "$env:FILTERTESTS" -ExcludeTests "$env:EXCLUDETESTS"' in command
    # Azure leaves $(name) literal when a matrix value is empty.
    for name in {key for group in matrix.values() for key, value in group.items() if not value}:
        assert f"$({name})" not in command


def test_windows_stress_builds_once_and_shares_attempt_scoped_artifact(
    stress_pipeline, windows_stress_job
):
    stage = next(s for s in stress_pipeline["stages"] if s["stage"] == "Stress_Windows")
    build = next(j for j in stage["jobs"] if j["job"] == "Build_Odbc_Windows")
    assert build["pool"] == windows_stress_job["pool"]
    assert "strategy" not in build
    assert build["timeoutInMinutes"] == 120
    assert windows_stress_job["dependsOn"] == build["job"]
    step = next(s for s in build["steps"] if s.get("name") == "buildDrop")
    assert "-BuildOnly" in step["pwsh"]
    assert "$buildJobs = [Math]::Min(4, [Environment]::ProcessorCount)" in step["pwsh"]
    assert "-BuildJobs $buildJobs" in step["pwsh"]
    assert '-OutDir "$(Build.ArtifactStagingDirectory)\\odbc-e2e"' in step["pwsh"]
    assert "OdbcStress_Windows_$(System.JobAttempt)" in step["pwsh"]
    assert "isOutput=true" in step["pwsh"]
    publish = next(s for s in build["steps"] if s.get("task") == "PublishPipelineArtifact@1")
    assert publish["inputs"]["artifact"] == "$(buildDrop.artifactName)"
    assert publish.get("condition", "succeeded()") == "succeeded()"
    assert windows_stress_job["variables"]["odbcDropArtifact"] == (
        "$[ dependencies.Build_Odbc_Windows.outputs['buildDrop.artifactName'] ]"
    )
    download = next(
        s for s in windows_stress_job["steps"]
        if s.get("task") == "DownloadPipelineArtifact@2"
    )
    assert download["inputs"] == {
        "buildType": "current",
        "artifactName": "$(odbcDropArtifact)",
        "targetPath": "$(Build.SourcesDirectory)\\mssql-odbc\\tests\\e2e",
    }
    deps = next(
        s for s in windows_stress_job["steps"]
        if s.get("template") == "templates/install-dependencies.yml"
    )
    assert deps["parameters"]["skipRustupInstall"] is True
    assert deps["parameters"]["enableJsDeps"] is False
    assert not any(
        s.get("template") == "templates/cargo-authenticate-template.yml"
        for s in windows_stress_job["steps"]
    )


_WINDOWS_E2E = _ROOT / "mssql-odbc" / "tests" / "e2e" / "run_e2e.ps1"


def test_windows_pr_e2e_bounds_build_and_test_workers():
    branch = next(
        value for step in load_template("build-template.yml")["steps"]
        for key, value in step.items()
        if key.startswith("${{ if ") and "parameters.enableOdbcE2E" in key
    )
    command = next(step["pwsh"] for step in branch if "pwsh" in step)
    assert "$buildJobs = [Environment]::ProcessorCount" in command
    assert "$testJobs = [Math]::Min(8, [Environment]::ProcessorCount)" in command
    assert "-BuildJobs $buildJobs -TestJobs $testJobs" in command
    assert "-Retries 3 -Coverage" in command
    assert "-CompareWithMsodbcsql" in command


def test_windows_arm_e2e_bounds_build_and_test_workers():
    steps = load_template("odbc-e2e-windows-remote-sql-template.yml")["steps"]
    command = next(s["pwsh"] for s in steps if s.get("displayName") == "Run ODBC C++ e2e tests")
    assert "$buildJobs = [Environment]::ProcessorCount" in command
    assert "$testJobs = [Math]::Min(4, [Environment]::ProcessorCount)" in command
    assert "-BuildJobs $buildJobs -TestJobs $testJobs" in command


def test_unix_pr_e2e_bounds_test_workers():
    container = (_TEMPLATES / "build-template-container.yml").read_text(encoding="utf-8")
    assert '-e ODBC_E2E_TEST_JOBS="$(( $(nproc) < 4 ? $(nproc) : 4 ))"' in container
    wrapper = (_ROOT / ".pipeline" / "scripts" / "containerized-odbc-e2e.sh").read_text(
        encoding="utf-8"
    )
    assert '--test-jobs="${ODBC_E2E_TEST_JOBS:-1}"' in wrapper
    stages = (_TEMPLATES / "validation-stages.yml").read_text(encoding="utf-8")
    assert '--test-jobs="$(( cpus < 4 ? cpus : 4 ))"' in stages


def test_rust_coverage_publishes_only_cobertura():
    for path in (
        _TEMPLATES / "build-template.yml",
        _ROOT / ".pipeline" / "scripts" / "containerized-test.sh",
    ):
        content = path.read_text(encoding="utf-8")
        assert "--lcov" not in content, path
        assert "--cobertura" in content, path


def test_container_coverage_merges_profraw_instead_of_one_file_per_process():
    script = (_ROOT / ".pipeline" / "scripts" / "containerized-test.sh").read_text(
        encoding="utf-8"
    )
    match = re.search(r"^export LLVM_PROFILE_FILE_NAME='([^']+)'$", script, re.MULTILINE)
    assert match, "per-process .profraw files exhaust the Linux agent disk"
    name = match.group(1)
    assert "%p" not in name
    assert re.search(r"%[1-9]m", name)
    assert name.endswith(".profraw")
    assert match.start() < script.index("cargo llvm-cov nextest")


def test_coverage_merge_fails_when_inputs_exist_but_merge_did_not_finish():
    stages = load_template("validation-stages.yml")["stages"]
    coverage = next(stage for stage in stages if stage["stage"] == "Coverage")
    steps = next(job for job in coverage["jobs"] if job["job"] == "Merge_Coverage")["steps"]
    names = [step.get("displayName") for step in steps]
    merge = steps[names.index("Merge Cobertura reports")]
    guard = steps[names.index("Merge Cobertura reports") + 1]
    assert guard["displayName"] == "Fail when merged coverage is missing"
    script = merge["bash"]
    assert script.index("variable=coverageInputs") < script.index("merge-cobertura.py")
    assert script.index("merge-cobertura.py") < script.index("variable=coverageMerged")
    assert "eq(variables['coverageInputs'], 'true')" in guard["condition"]
    assert "ne(variables['coverageMerged'], 'true')" in guard["condition"]
    assert "exit 1" in guard["bash"]


def merge_coverage_script():
    stages = load_template("validation-stages.yml")["stages"]
    coverage = next(stage for stage in stages if stage["stage"] == "Coverage")
    steps = next(job for job in coverage["jobs"] if job["job"] == "Merge_Coverage")["steps"]
    return next(step for step in steps if step.get("displayName") == "Merge Cobertura reports")["bash"]


@pytest.mark.skipif(_BASH is None, reason="needs Bash")
@pytest.mark.parametrize("present", [(), ("cov-rust-linux/cobertura.xml",)])
def test_coverage_merge_runs_with_any_input_and_fails_with_none(tmp_path, present):
    for directory in (
        "cov-rust-windows", "cov-rust-linux", "cov-rust-macos", "cov-odbc-e2e-linux",
        "cov-odbc-e2e-windows", "cov-python", "cov-pycore-rust",
    ):
        (tmp_path / "ws" / directory).mkdir(parents=True)
    for report in present:
        (tmp_path / "ws" / report).write_text("<coverage/>", encoding="utf-8")
    script = merge_coverage_script()
    script = script.replace("$(Pipeline.Workspace)", "ws").replace("$(Build.SourcesDirectory)", "src")
    (tmp_path / "run.sh").write_text(
        "python3() { printf '%s\\n' \"$@\" > merge-args; }\n" + script,
        encoding="utf-8", newline="\n",
    )
    result = subprocess.run(
        [_BASH, "run.sh"], cwd=tmp_path, capture_output=True, text=True, timeout=30
    )
    if present:
        assert result.returncode == 0, result.stdout + result.stderr
        assert "variable=coverageMerged]true" in result.stdout
        args = (tmp_path / "merge-args").read_text(encoding="utf-8").splitlines()
        assert args[-1] == "ws/cov-rust-linux/cobertura.xml"
    else:
        assert result.returncode != 0, result.stdout + result.stderr
        assert "task.logissue type=error]No coverage inputs" in result.stdout
        assert "variable=coverageInputs" not in result.stdout
        assert not (tmp_path / "merge-args").exists()


@pytest.mark.skipif(_BASH is None, reason="needs Bash")
@pytest.mark.parametrize("fetch_exit", [0, 1])
def test_container_tests_fetch_locked_dependencies_before_frozen_run(tmp_path, fetch_exit):
    script = (_ROOT / ".pipeline" / "scripts" / "containerized-test.sh").read_text(
        encoding="utf-8"
    )
    script = script.replace("source ~/.cargo/env", ":")
    script = script.replace("update-ca-certificates", ":")
    script = script.replace("/workspace/scripts/generate_mock_tds_server_certs.sh", ":")
    script = script.replace("/workspace", ".")
    (tmp_path / "run.sh").write_text(
        f"""cargo() {{
    printf '%s\\n' "$*" >> calls
    if [ "$1" = fetch ]; then
        [ "$*" = "fetch --locked" ] || return 90
        [ {fetch_exit} -eq 0 ] || return {fetch_exit}
        touch fetched
    elif [ "$2" = nextest ]; then
        [ -f fetched ] || return 91
        case " $* " in *" --frozen "*) ;; *) return 92 ;; esac
    fi
}}
{script}""",
        encoding="utf-8", newline="\n",
    )
    result = subprocess.run(
        [_BASH, "run.sh"], cwd=tmp_path, capture_output=True, text=True, timeout=30
    )
    assert result.returncode == fetch_exit, result.stdout + result.stderr
    calls = (tmp_path / "calls").read_text(encoding="utf-8").splitlines()
    assert calls[0] == "fetch --locked"
    if fetch_exit:
        assert calls == ["fetch --locked"]
    else:
        assert len(calls) == 3
        assert calls[1].startswith("llvm-cov nextest ")
        assert calls[2].startswith("llvm-cov report ")


def test_container_pool_validation_receives_sql_and_preserves_unit_results():
    steps = load_template("build-template-container.yml")["steps"]
    run = next(
        step for step in steps if step.get("displayName") == "Run Rust unit tests (mssql-py-core)"
    )
    assert "--network testnet" in run["script"]
    for setting in (
        "-e SQL_PASSWORD",
        '-e DB_HOST="sql1"',
        '-e DB_USERNAME="sa"',
        '-e TRUST_SERVER_CERTIFICATE="true"',
    ):
        assert setting in run["script"]
    assert run["env"]["SQL_PASSWORD"] == "$(SQL_PASSWORD)"
    script = (_ROOT / ".pipeline" / "scripts" / "containerized-pycore-rust-test.sh").read_text(
        encoding="utf-8"
    )
    assert "set -e\n" in script
    # mssql-py-core is outside the workspace the build fetched: its crates are
    # fetched before any offline (--frozen) run.
    assert "\ncargo fetch\n" in script
    assert script.index("\ncargo fetch\n") < script.index("nextest --frozen")
    assert "--test pool_sql -E 'test(live_)'" in script
    assert "--run-ignored only --profile pool-sql" in script
    assert script.index("--profile ci") < script.index("--profile pool-sql")
    assert script.index("--profile pool-sql") < script.index("cargo llvm-cov report")
    publish = next(
        step for step in steps
        if step.get("displayName") == "Publish mssql-py-core Rust test results"
    )
    for profile in ("ci", "pool-sql"):
        assert f"/target/nextest/{profile}/junit.xml" in publish["inputs"]["testResultsFiles"]


def test_kerberos_archive_flag_matches_bash_comparison():
    template = (_TEMPLATES / "kerberos-test-template.yml").read_text(encoding="utf-8")
    # Template expressions render booleans as True/False.
    assert "USE_ARCHIVE: '${{ lower(parameters.useArchive) }}'" in template
    assert 'if [ "$USE_ARCHIVE" = "true" ]; then' in template


@pytest.mark.skipif(
    any(shutil.which(tool) is None for tool in ("cargo", "cargo-nextest")),
    reason="needs Cargo and nextest",
)
def test_nextest_config_works_without_driver_crate(tmp_path):
    (tmp_path / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["mssql-tds"]\nresolver = "2"\n', encoding="utf-8"
    )
    crate = tmp_path / "mssql-tds"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text(
        '[package]\nname = "mssql-tds"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (crate / "src" / "lib.rs").write_text(
        "#[test]\nfn kerberos_fixture() {}\n", encoding="utf-8"
    )
    (tmp_path / ".config").mkdir()
    shutil.copyfile(_ROOT / ".config" / "nextest.toml", tmp_path / ".config" / "nextest.toml")
    result = subprocess.run(
        ["cargo", "nextest", "list", "--offline", "--profile", "ci"],
        cwd=tmp_path, capture_output=True, text=True, timeout=120,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "kerberos_fixture" in result.stdout


# Stands in for docker against one fake container whose filesystem is
# $FAKE_CONTAINER_ROOT. A test run fails as nextest does without the workspace.
_FAKE_DOCKER = r"""#!/bin/bash
root="$FAKE_CONTAINER_ROOT"
cmd=$1; shift
case "$cmd" in
  ps) echo kerberos-client-ubuntu22 ;;
  cp)
    src=$1; dst=$2
    case "$src" in *:/*) src="$root/${src#*:/}" ;; esac
    case "$dst" in *:/*) dst="$root/${dst#*:/}" ;; esac
    cp "$src" "$dst" ;;
  exec)
    while [ $# -gt 0 ]; do
      case "$1" in -i) shift ;; -e) shift 2 ;; *) break ;; esac
    done
    shift
    case "$*" in
      "kvno MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL")
        if [ "$FAKE_KVNO_MODE" = missing-registered ]; then
          echo "kvno: Server not found in Kerberos database" >&2
          exit 1
        fi
        echo "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL: kvno = 1" ;;
      "kvno MSSQLSvc/sql.example.local@EXAMPLE.LOCAL"|"kvno MSSQLSvc/sql.example.local:14333@EXAMPLE.LOCAL")
        case "$FAKE_KVNO_MODE:$*" in
          "portless-resolves:kvno MSSQLSvc/sql.example.local@EXAMPLE.LOCAL"|"wrong-port-resolves:kvno MSSQLSvc/sql.example.local:14333@EXAMPLE.LOCAL")
            echo "$2: kvno = 1" ;;
          "kdc-unreachable:"*)
            echo "kvno: Cannot contact any KDC for requested realm" >&2
            exit 1 ;;
          *)
            echo "kvno: Server not found in Kerberos database" >&2
            exit 1 ;;
        esac ;;
      kvno*) echo "unexpected principal: $*" >&2; exit 2 ;;
      "mkdir -p /workspace") mkdir -p "$root/workspace" ;;
      "tar -xf - -C /workspace") tar -xf - -C "$root/workspace" ;;
      "bash -c cat > /workspace/Cargo.toml") cat > "$root/workspace/Cargo.toml" ;;
      *"cargo nextest run"*|*"cargo test"*)
        echo run >> "$FAKE_DOCKER_LOG"
        if [ ! -f "$root/workspace/Cargo.toml" ]; then
          echo "error: workspace root manifest at /workspace/Cargo.toml does not exist" >&2
          exit 101
        fi
        if [[ "$*" == *"--archive-file"* ]] && [ ! -d "$root/workspace/mssql-rs" ]; then
          echo "error: for mssql-rs, current directory /workspace/mssql-rs is not a directory" >&2
          exit 101
        fi
        if [ ! -f "$root/workspace/.config/nextest.toml" ]; then
          echo "error: profile ci not found" >&2
          exit 101
        fi
        mkdir -p "$root/workspace/target/nextest/ci"
        echo "<testsuites/>" > "$root/workspace/target/nextest/ci/junit.xml" ;;
    esac ;;
  *) echo "unexpected docker $cmd" >&2; exit 2 ;;
esac
"""


def _kerberos_runner(
    tmp_path, *, lockfile=False, archive=True, config=True, kvno_mode="valid"
):
    repo = tmp_path / "repo"
    runner = repo / "kerberos-test" / "run-kerberos-tests.sh"
    runner.parent.mkdir(parents=True)
    shutil.copyfile(_ROOT / "kerberos-test" / "run-kerberos-tests.sh", runner)
    shutil.copyfile(
        _ROOT / "kerberos-test" / "test-port-mismatch.sh",
        runner.parent / "test-port-mismatch.sh",
    )
    (runner.parent / ".env").write_text("KERBEROS_TEST_USER_PASSWORD=pw\n", newline="\n")
    (repo / "Cargo.toml").write_text("# full workspace manifest\n")
    for crate in ("mssql-tds", "mssql-tds-cli", "mssql-mock-tds", "mssql-rs"):
        (repo / crate / "target").mkdir(parents=True)
        (repo / crate / "Cargo.toml").write_text(f'[package]\nname = "{crate}"\n')
        (repo / crate / "target" / "stale").write_text("")
    if config:
        (repo / ".config").mkdir()
        (repo / ".config" / "nextest.toml").write_text("[profile.ci]\n")
    if lockfile:
        (repo / "Cargo.lock").write_text("version = 4\n")
    if archive:
        (repo / "tdslib-nextest.tar.zst").write_bytes(b"archive")
    stub = tmp_path / "bin"
    stub.mkdir()
    (stub / "docker").write_text(_FAKE_DOCKER, newline="\n")
    (stub / "docker").chmod(0o755)
    (tmp_path / "container").mkdir()
    env = dict(
        os.environ,
        PATH=f"{stub}{os.pathsep}{os.environ['PATH']}",
        FAKE_CONTAINER_ROOT=(tmp_path / "container").as_posix(),
        FAKE_DOCKER_LOG=(tmp_path / "docker.log").as_posix(),
        FAKE_KVNO_MODE=kvno_mode,
    )

    def run(*args):
        result = subprocess.run(
            [_BASH, str(runner), "ubuntu22", *args], cwd=tmp_path, env=env,
            capture_output=True, text=True, timeout=60,
        )
        log = tmp_path / "docker.log"
        runs = len(log.read_text().splitlines()) if log.exists() else 0
        return result, runs

    return run, tmp_path / "container" / "workspace", runner.parent


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("lockfile", [False, True])
@pytest.mark.parametrize(("args", "runs"), [(("--ci", "--archive"), 1), (("--ci",), 2)])
def test_kerberos_runner_stages_workspace_before_tests(tmp_path, args, runs, lockfile):
    run, workspace, script_dir = _kerberos_runner(tmp_path, lockfile=lockfile)
    result, test_runs = run(*args)

    assert result.returncode == 0, result.stdout + result.stderr
    assert "Verified: the registered TCP port resolves" in result.stdout
    assert test_runs == runs
    manifest = (workspace / "Cargo.toml").read_text()
    assert '"mssql-tds",' in manifest and '"mssql-rs",' in manifest
    assert "full workspace manifest" not in manifest
    assert (workspace / ".config" / "nextest.toml").is_file()
    assert (workspace / "mssql-tds" / "Cargo.toml").is_file()
    assert (workspace / "mssql-rs" / "Cargo.toml").is_file()
    assert not (workspace / "mssql-tds" / "target").exists()
    # CI checkouts have no Cargo.lock (it is gitignored); tar must not fail on it.
    assert (workspace / "Cargo.lock").exists() == lockfile
    assert "Cannot stat" not in result.stderr
    assert (workspace / "tdslib-nextest.tar.zst").exists() == ("--archive" in args)
    assert (script_dir / "test-results" / "ubuntu22" / "junit.xml").is_file()


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_kerberos_archive_mode_requires_archive_before_copying(tmp_path):
    run, workspace, _ = _kerberos_runner(tmp_path, archive=False)
    result, test_runs = run("--ci", "--archive")

    assert result.returncode == 1
    assert "ERROR: Archive not found" in result.stdout
    assert test_runs == 0
    assert not (workspace / "Cargo.toml").exists()


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("args", [("--ci", "--archive"), ("--ci",)])
def test_kerberos_runner_fails_when_workspace_copy_fails(tmp_path, args):
    run, _, _ = _kerberos_runner(tmp_path, config=False)
    result, test_runs = run(*args)

    assert result.returncode != 0
    assert ".config" in result.stderr
    assert test_runs == 0


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("args", [("--ci", "--archive"), ("--ci",)])
@pytest.mark.parametrize(
    ("mode", "error"),
    [
        ("missing-registered", "Server not found in Kerberos database"),
        ("portless-resolves", "Unregistered principal unexpectedly resolved"),
        ("wrong-port-resolves", "Unregistered principal unexpectedly resolved"),
        ("kdc-unreachable", "Expected an unknown principal"),
    ],
)
def test_kerberos_runner_rejects_an_invalid_principal_fixture(tmp_path, args, mode, error):
    run, workspace, _ = _kerberos_runner(tmp_path, kvno_mode=mode)
    result, test_runs = run(*args)

    assert result.returncode == 1, result.stdout + result.stderr
    assert error in result.stdout + result.stderr
    assert test_runs == 0
    assert not (workspace / "Cargo.toml").exists()


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("args", "expected"),
    [("", "1"), ("--test-jobs=4", "4"), ("--test-jobs=0004", "0004"),
     ("--test-jobs=64", "64"), ("--test-jobs=0", None), ("--test-jobs=65", None),
     ("--test-jobs=9223372036854775808", None), ("--test-jobs=x", None),
     ("--test-jobs=", None)],
)
def test_unix_e2e_validates_test_jobs(tmp_path, args, expected):
    runner = (_ROOT / "mssql-odbc" / "tests" / "e2e" / "run_e2e.sh").read_text(
        encoding="utf-8"
    )
    function = re.search(r"^parse_args\(\) \{\n.*?^\}", runner, re.M | re.S)
    assert function, "parse_args not found"
    script = f"""
set -euo pipefail
TEST_JOBS=1
CTEST_ARGS=()
usage() {{ :; }}
{function.group()}
parse_args {args}
printf "jobs:%s\\n" "$TEST_JOBS"
"""
    script_path = tmp_path / "parse.sh"
    script_path.write_text(script, encoding="utf-8", newline="\n")
    result = subprocess.run(
        [_BASH, script_path.name], cwd=tmp_path, capture_output=True, text=True,
    )
    if expected is None:
        assert result.returncode == 2
        assert "--test-jobs must be an integer from 1 to 64" in result.stderr
    else:
        assert result.returncode == 0, result.stdout + result.stderr
        assert f"jobs:{expected}" in result.stdout.splitlines()


@pytest.mark.skipif(
    any(shutil.which(tool) is None for tool in ("cmake", "ctest")),
    reason="needs CMake and CTest",
)
def test_e2e_ctest_registration_protects_shared_resources(tmp_path):
    # Configure the real project without downloading or compiling Google Test.
    gtest = tmp_path / "googletest"
    gtest.mkdir()
    (gtest / "CMakeLists.txt").write_text(
        "add_library(gtest INTERFACE)\nadd_library(gtest_main INTERFACE)\n",
        encoding="utf-8",
    )
    build = tmp_path / "build"
    result = subprocess.run(
        ["cmake", "-S", str(_WINDOWS_E2E.parent), "-B", str(build),
         f"-DFETCHCONTENT_SOURCE_DIR_GOOGLETEST={gtest}",
         "-DODBC_E2E_CONCURRENT=ON"],
        capture_output=True, text=True, timeout=120,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    result = subprocess.run(
        ["ctest", "--show-only=json-v1", "-C", "Debug"], cwd=build,
        capture_output=True, text=True, check=True,
    )
    tests = {
        test["name"]: {prop["name"]: prop["value"] for prop in test["properties"]}
        for test in json.loads(result.stdout)["tests"]
    }
    assert "escape_sequence_test_mt" in tests
    for name, props in tests.items():
        base = name.removesuffix("_mt")
        if name.endswith("_mt") and base not in tests:
            assert "mt_weekly" in props["LABELS"]
        else:
            assert props["RESOURCE_LOCK"] == [base]
        assert props.get("RUN_SERIAL", False) == (base == "col_attribute_test")


def _run_e2e_functions(tmp_path, names, body):
    command = r"""
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
foreach ($name in $env:FUNCTIONS -split ',') {
    $function = $ast.Find({ param($n)
        $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $n.Name -eq $name
    }, $true)
    . ([scriptblock]::Create($function.Extent.Text))
}
$script:IsCI = $true
$ScriptDir = $env:FIXTURE
""" + body
    return subprocess.run(
        ["pwsh", "-NoProfile", "-NonInteractive", "-Command", command],
        env={**os.environ, "RUNNER": str(_WINDOWS_E2E), "FIXTURE": str(tmp_path),
             "FUNCTIONS": ",".join(names)},
        cwd=tmp_path, capture_output=True, text=True, timeout=60,
    )


# Defined after the script's functions, so it shadows the cmdlet the way the
# broken Windows ARM session did (PR build 203547).
_BROKEN_GET_CONTENT = r"""
function Get-Content { throw [System.NullReferenceException]::new('Object reference not set to an instance of an object.') }
"""


@pytest.mark.skipif(shutil.which("pwsh") is None, reason="needs pwsh")
def test_e2e_junit_read_survives_a_failing_get_content(tmp_path):
    (tmp_path / "junit.xml").write_text(
        '<testsuite><testcase name="a"/><testcase name="b"><failure/></testcase></testsuite>',
        encoding="utf-8",
    )
    result = _run_e2e_functions(
        tmp_path, ["Write-FailureDiagnostics", "Read-JunitXml", "Assert-TestsExecuted",
                   "Get-JunitResults"],
        _BROKEN_GET_CONTENT + r"""
Assert-TestsExecuted (Join-Path $ScriptDir 'junit.xml') 'mssql-odbc'
$map = Get-JunitResults (Join-Path $ScriptDir 'junit.xml')
Write-Host "a=$($map['a']) b=$($map['b'])"
""",
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "mssql-odbc leg executed 2 test(s)." in result.stdout
    assert "a=PASS b=FAIL" in result.stdout
    assert "System.NullReferenceException" in result.stdout
    assert "reading it directly" in result.stdout


@pytest.mark.skipif(shutil.which("pwsh") is None, reason="needs pwsh")
@pytest.mark.parametrize("junit", [None, "", "<testsuite/>", "<testsuite><testcase name='REPORT_BODY'/>"])
def test_e2e_empty_or_unreadable_junit_still_fails_with_its_cause(tmp_path, junit):
    if junit is not None:
        (tmp_path / "junit.xml").write_text(junit, encoding="utf-8")
    last_test = tmp_path / "build" / "Testing" / "Temporary"
    last_test.mkdir(parents=True)
    (last_test / "LastTest.log").write_text("last test output", encoding="utf-8")
    result = _run_e2e_functions(
        tmp_path, ["Write-FailureDiagnostics", "Read-JunitXml", "Assert-TestsExecuted"],
        _BROKEN_GET_CONTENT + r"""
try {
    Assert-TestsExecuted (Join-Path $ScriptDir 'junit.xml') 'mssql-odbc'
} catch {
    Write-Host "THROWN: $($_.Exception.Message)"
}
""",
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "THROWN: No tests were executed for 'mssql-odbc'" in result.stdout
    assert "could not read" in result.stdout
    cause = {
        None: "JUnit file not found",
        "": "JUnit file is empty",
        "<testsuite/>": None,
        "<testsuite><testcase name='REPORT_BODY'/>": "is not valid XML",
    }[junit]
    if cause:
        assert cause in result.stdout
    assert "REPORT_BODY" not in result.stdout + result.stderr


@pytest.mark.skipif(
    any(shutil.which(tool) is None for tool in ("pwsh", "ctest")),
    reason="needs PowerShell and CTest",
)
@pytest.mark.parametrize(
    ("test_jobs", "full_output"),
    [(1, False), (2, False), (4, False), (1, True)],
)
def test_windows_ctest_workers_preserve_isolation_retries_and_results(
    tmp_path, test_jobs, full_output
):
    build = tmp_path / "build"
    build.mkdir()
    worker = tmp_path / "worker.py"
    worker.write_text(
        "import json, os, sys, time\n"
        "from pathlib import Path\n"
        "name = sys.argv[1]\n"
        "target = os.environ['ODBC_TEST_TARGET']\n"
        "path = Path(f'{target}-{name}.json')\n"
        "failed = Path(f'{target}-{name}-failed.json')\n"
        "retry = name == 'retry' and not failed.exists()\n"
        "if retry: path = failed\n"
        "start = time.monotonic()\n"
        "time.sleep(0.3)\n"
        "path.write_text(json.dumps(dict(start=start, end=time.monotonic(),\n"
        "    target=target, driver=os.environ['ODBC_TEST_DRIVER'],\n"
        "    dll=os.environ.get('MSSQL_ODBC_DLL', ''),\n"
        "    threads=os.environ['MSSQL_ODBC_MT_THREADS'])))\n"
        "if not retry:\n"
        "    print('x' * 2048)\n"
        "    print('[  PASSED  ] 1 test.')\n"
        "sys.exit(1 if retry else 0)\n",
        encoding="utf-8",
    )
    names = ("one", "one_mt", "two", "exclusive", "retry")
    (build / "CTestTestfile.cmake").write_text(
        "\n".join(
            f'add_test({name} "{Path(sys.executable).as_posix()}" '
            f'"{worker.as_posix()}" {name})'
            for name in names
        ) + '\nset_tests_properties(one one_mt PROPERTIES RESOURCE_LOCK one)\n'
        'set_tests_properties(exclusive PROPERTIES RUN_SERIAL TRUE)\n',
        encoding="utf-8",
    )
    command = r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
foreach ($name in @('Invoke-CtestRun', 'Read-JunitXml', 'Assert-TestsExecuted')) {
    $function = $ast.Find({ param($n)
        $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $n.Name -eq $name
    }, $true)
    . ([scriptblock]::Create($function.Extent.Text))
}
$ScriptDir = $env:FIXTURE
$TestJobs = [int]$env:TEST_JOBS
$Retries = 1
$FilterTests = ''
$ExcludeTests = ''
$script:MtStress = $false
$env:ODBC_TEST_TARGET = 'outer'
$env:ODBC_TEST_DRIVER = 'outer'
$env:MSSQL_ODBC_DLL = 'outer'
$env:MSSQL_ODBC_MT_THREADS = '8'
foreach ($leg in @('mssql-odbc', 'msodbcsql')) {
    $dll = if ($leg -eq 'mssql-odbc') { 'fixture.dll' } else { '' }
    $rc = Invoke-CtestRun $leg "junit-$leg.xml" "$leg driver" $dll @{ MSSQL_ODBC_MT_THREADS = '2' }
    if ($rc -ne 0) { throw "CTest failed: $rc" }
    Assert-TestsExecuted "$ScriptDir\build\junit-$leg.xml" $leg
    if ($env:ODBC_TEST_TARGET -ne 'outer' -or $env:ODBC_TEST_DRIVER -ne 'outer' -or
        $env:MSSQL_ODBC_DLL -ne 'outer' -or $env:MSSQL_ODBC_MT_THREADS -ne '8') {
        throw 'Leg environment was not restored'
    }
}
"""
    env = {**os.environ, "RUNNER": str(_WINDOWS_E2E), "FIXTURE": str(tmp_path),
           "TEST_JOBS": str(test_jobs), "CTEST_PARALLEL_LEVEL": "64",
           "ODBC_E2E_FULL_TEST_OUTPUT": str(int(full_output))}
    result = subprocess.run(
        ["pwsh", "-NoProfile", "-Command", command], env=env,
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    legs = {}
    for leg in ("mssql-odbc", "msodbcsql"):
        assert f"{leg} leg executed 5 test(s)" in result.stdout
        assert (build / f"junit-{leg}.xml").is_file()
        output = ET.parse(build / f"junit-{leg}.xml").findtext(
            ".//testcase[@name='one']/system-out", ""
        )
        assert ("[  PASSED  ] 1 test." in output) == full_output
        records = {
            name: json.loads((build / f"{leg}-{name}.json").read_text(encoding="utf-8"))
            for name in names
        }
        records["retry-failed"] = json.loads(
            (build / f"{leg}-retry-failed.json").read_text(encoding="utf-8")
        )
        legs[leg] = records
        for record in records.values():
            assert record["driver"] == f"{leg} driver"
            assert record["dll"] == ("fixture.dll" if leg == "mssql-odbc" else "")
            assert record["threads"] == "2"

        def overlap(a, b):
            return a["start"] < b["end"] and b["start"] < a["end"]

        assert not overlap(records["one"], records["one_mt"])
        assert not any(
            overlap(records["exclusive"], record)
            for name, record in records.items() if name != "exclusive"
        )
        events = sorted(
            (record[key], delta) for record in records.values()
            for key, delta in (("start", 1), ("end", -1))
        )
        active = peak = 0
        for _, delta in events:
            active += delta
            peak = max(peak, active)
        assert peak <= test_jobs
        if test_jobs > 1:
            assert peak > 1
    assert max(record["end"] for record in legs["mssql-odbc"].values()) <= min(
        record["start"] for record in legs["msodbcsql"].values()
    )


def _require_windows_cpp_toolchain():
    vswhere = Path(os.environ["ProgramFiles(x86)"]) / (
        "Microsoft Visual Studio/Installer/vswhere.exe"
    )
    if not vswhere.is_file():
        pytest.skip("needs Visual Studio C++ build tools")
    compiler = subprocess.run(
        [str(vswhere), "-latest", "-products", "*", "-requires",
         "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "installationPath"],
        capture_output=True, text=True, check=True,
    )
    if not compiler.stdout.strip():
        pytest.skip("needs Visual Studio C++ build tools")


@pytest.fixture(scope="module")
def windows_native_smoke(tmp_path_factory):
    _require_windows_cpp_toolchain()
    source = tmp_path_factory.mktemp("native-smoke")
    (source / "CMakeLists.txt").write_text(
        "cmake_minimum_required(VERSION 3.15)\nproject(fixture LANGUAGES CXX)\n"
        "add_executable(smoke_test smoke.cpp)\n",
        encoding="utf-8",
    )
    (source / "smoke.cpp").write_text(
        "#include <cstdlib>\n"
        "int main(int argc, char** argv) { return argc > 1 ? std::atoi(argv[1]) : 0; }\n",
        encoding="utf-8",
    )
    env = dict(os.environ)
    env.pop("CMAKE_GENERATOR", None)
    env.pop("CMAKE_GENERATOR_PLATFORM", None)
    build = source / "build"
    for args in (
        ["cmake", "-S", str(source), "-B", str(build)],
        ["cmake", "--build", str(build), "--config", "Debug", "--parallel", "2"],
    ):
        result = subprocess.run(args, env=env, capture_output=True, text=True, timeout=120)
        assert result.returncode == 0, result.stdout + result.stderr
    return build / "Debug" / "smoke_test.exe"


@pytest.mark.skipif(
    sys.platform != "win32" or any(shutil.which(tool) is None for tool in ("pwsh", "cmake", "ctest")),
    reason="needs Windows CMake, CTest, and PowerShell",
)
@pytest.mark.parametrize("build_jobs", [None, 2])
def test_windows_build_only_parallelizes_and_stages_real_cpp_binaries(tmp_path, build_jobs):
    _require_windows_cpp_toolchain()
    producer = tmp_path / "producer" / "mssql-odbc" / "tests" / "e2e"
    producer.mkdir(parents=True)
    (producer / "CMakeLists.txt").write_text(
        "cmake_minimum_required(VERSION 3.15)\nproject(fixture LANGUAGES CXX)\n"
        "enable_testing()\nadd_executable(smoke_test smoke.cpp)\n"
        "add_test(NAME smoke_test COMMAND smoke_test)\n",
        encoding="utf-8",
    )
    (producer / "smoke.cpp").write_text("int main() { return 0; }\n", encoding="utf-8")
    finalize = producer.parents[1] / "scripts"
    finalize.mkdir()
    shutil.copy2(_ROOT / "mssql-odbc" / "scripts" / "finalize-artifact.ps1", finalize)
    target = tmp_path / "cargo-target" / "debug"
    target.mkdir(parents=True)
    for name in ("mssqlodbc.dll", "mssqlodbc.pdb"):
        (target / name).write_bytes(b"fixture")
    artifact = tmp_path / "drop"
    command = r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
$main = $ast.EndBlock.Statements |
    Where-Object { $_ -is [System.Management.Automation.Language.TryStatementAst] } |
    Select-Object -Last 1
$mocks = @'
function cargo {
    if ($args[0] -eq 'metadata') {
        @{ target_directory = $env:CARGO_FIXTURE } | ConvertTo-Json -Compress
    } elseif ($args[0] -ne 'build') { throw "Unexpected cargo args: $args" }
    $global:LASTEXITCODE = 0
}
function cmake {
    ($args -join ' ') | Add-Content $env:CMAKE_LOG
    & $env:REAL_CMAKE @args
}
function Set-MtProfile { throw 'Build-only must not set a stress profile' }
function Initialize-DevSqlEnv { throw 'Build-only must not connect to SQL Server' }
function Save-OriginalRegistration { throw 'Build-only must not access the registry' }
function Restore-Registration { throw 'Build-only must not access the registry' }
'@
$source = [IO.File]::ReadAllText($env:RUNNER).Insert($main.Extent.StartOffset, $mocks + "`n")
$runner = Join-Path $env:PRODUCER 'run_e2e.ps1'
[IO.File]::WriteAllText($runner, $source)
$buildArgs = @{}
if ($env:BUILD_JOBS) { $buildArgs.BuildJobs = [int]$env:BUILD_JOBS }
Set-Location (Split-Path -Parent $env:DROP)
& $runner -BuildOnly -OutDir (Split-Path -Leaf $env:DROP) @buildArgs
"""
    log = tmp_path / "cmake.log"
    env = {**os.environ, "RUNNER": str(_WINDOWS_E2E), "PRODUCER": str(producer),
           "CARGO_FIXTURE": str(target.parent), "DROP": str(artifact),
           "REAL_CMAKE": shutil.which("cmake"), "CMAKE_LOG": str(log),
           "BUILD_JOBS": str(build_jobs) if build_jobs else ""}
    env.pop("CMAKE_GENERATOR", None)
    env.pop("CMAKE_GENERATOR_PLATFORM", None)
    result = subprocess.run(["pwsh", "-NoProfile", "-Command", command],
                            env=env, capture_output=True, text=True, timeout=120)
    assert result.returncode == 0, result.stdout + result.stderr
    expected_jobs = build_jobs if build_jobs else 1
    assert f"--build build --config Debug --parallel {expected_jobs}" in log.read_text(encoding="utf-8")
    assert (artifact / "build" / "Debug" / "smoke_test.pdb").is_file()
    assert not (artifact / "build" / "CMakeCache.txt").exists()
    shutil.rmtree(producer.parents[2])
    consumer = tmp_path / "relocated real build"
    shutil.copytree(artifact, consumer)
    result = subprocess.run(["ctest", "-C", "Debug", "--output-on-failure"],
                            cwd=consumer / "build", capture_output=True, text=True)
    assert result.returncode == 0, result.stdout + result.stderr
    assert "100% tests passed" in result.stdout


@pytest.mark.skipif(
    sys.platform != "win32" or any(shutil.which(tool) is None for tool in ("pwsh", "cmake", "ctest")),
    reason="needs Windows CMake, CTest, and PowerShell",
)
@pytest.mark.parametrize(("exit_code", "filter_tests"), [(0, ""), (1, ""), (0, "^missing$")])
def test_windows_prebuilt_drop_relocates_and_runs_both_legs_without_compiling(
    tmp_path, windows_native_smoke, exit_code, filter_tests
):
    producer = tmp_path / "producer checkout" / "tests" / "e2e"
    debug = producer / "build" / "Debug"
    debug.mkdir(parents=True)
    shutil.copy2(windows_native_smoke, debug / "smoke_test.exe")
    for name in ("smoke_test.pdb", "mssqlodbc.dll", "mssqlodbc.pdb", "unused.lib"):
        (debug / name).write_bytes(b"fixture")
    (producer / "build" / "CMakeCache.txt").write_text("do not ship", encoding="utf-8")
    exe = (debug / "smoke_test.exe").as_posix()
    (producer / "build" / "CTestTestfile.cmake").write_text(
        f'add_test(smoke_test "{exe}" {exit_code})\n'
        f'add_test(smoke_test_mt "{exe}" {exit_code})\n'
        'set_tests_properties(smoke_test_mt PROPERTIES LABELS mt TIMEOUT 30 '
        'SKIP_RETURN_CODE 77)\nsubdirs("nested")\n',
        encoding="utf-8",
    )
    nested = producer / "build" / "nested"
    nested.mkdir()
    (nested / "CTestTestfile.cmake").write_text(
        f'add_test(nested_test "{exe}" 0)\n', encoding="utf-8"
    )
    artifact = tmp_path / "published drop"
    # Execute the production packaging function, without building or touching HKLM.
    command = r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
$function = $ast.Find({ param($n)
    $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
    $n.Name -eq 'Export-PrebuiltTests'
}, $true)
. ([scriptblock]::Create($function.Extent.Text))
$ScriptDir = $env:PRODUCER
Export-PrebuiltTests "$ScriptDir\build\Debug\mssqlodbc.dll" $env:DROP
"""
    env = {**os.environ, "RUNNER": str(_WINDOWS_E2E), "PRODUCER": str(producer),
           "DROP": str(artifact)}
    result = subprocess.run(["pwsh", "-NoProfile", "-Command", command],
                            env=env, capture_output=True, text=True)
    assert result.returncode == 0, result.stdout + result.stderr
    assert not (artifact / "build" / "CMakeCache.txt").exists()
    assert not (artifact / "build" / "Debug" / "unused.lib").exists()
    assert (artifact / "build" / "Debug" / "mssqlodbc.pdb").is_file()
    shutil.rmtree(producer.parents[1])
    consumer = tmp_path / "different consumer path" / "tests" / "e2e"
    shutil.copytree(artifact, consumer)
    registration = subprocess.run(
        ["ctest", "--show-only=json-v1", "-C", "Debug"], cwd=consumer / "build",
        capture_output=True, text=True, check=True,
    )
    tests = json.loads(registration.stdout)["tests"]
    assert {t["name"] for t in tests} == {"smoke_test", "smoke_test_mt", "nested_test"}
    for test in tests:
        assert Path(test["command"][0]).resolve() == consumer / "build" / "Debug" / "smoke_test.exe"
    props = {p["name"]: p["value"] for p in next(
        t for t in tests if t["name"] == "smoke_test_mt"
    )["properties"]}
    assert props["LABELS"] == ["mt"]
    assert props["TIMEOUT"] == 30
    assert props["SKIP_RETURN_CODE"] == 77

    # Isolate registry access; execute the production main block, CTest, stress
    # selection and parity reporting. Any compile attempt is a test failure.
    command = r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:RUNNER, [ref]$null, [ref]$null)
$main = $ast.EndBlock.Statements |
    Where-Object { $_ -is [System.Management.Automation.Language.TryStatementAst] } |
    Select-Object -Last 1
$mocks = @'
function cargo { throw 'Unexpected Cargo invocation in prebuilt mode' }
function cmake { throw 'Unexpected CMake invocation in prebuilt mode' }
function Save-OriginalRegistration {}
function Register-RustDriver([string]$DriverPath) {
    if (-not (Test-Path $DriverPath)) { throw 'Missing driver' }
}
function Restore-Registration {}
function Get-MsodbcsqlDriverPath { return "$PSScriptRoot\reference.dll" }
'@
$source = [IO.File]::ReadAllText($env:RUNNER).Insert($main.Extent.StartOffset, $mocks + "`n")
$runner = Join-Path $env:CONSUMER 'run_e2e.ps1'
[IO.File]::WriteAllText($runner, $source)
& $runner -SkipBuild -MtProfile weekly -CompareWithMsodbcsql -TestJobs 2 -FilterTests $env:FIXTURE_FILTER
"""
    (consumer / "reference.dll").write_bytes(b"reference")
    dumps = consumer / "build" / "mt-dumps"
    dumps.mkdir()
    (dumps / "fixture.dmp").write_bytes(b"fixture")
    env.update(CONSUMER=str(consumer), ODBC_TEST_SERVER="fixture",
               MSSQL_ODBC_MT_THREADS="8", MSSQL_ODBC_MT_ITERS="20",
               MSSQL_ODBC_MT_SKIP_MODES="none", FIXTURE_FILTER=filter_tests)
    result = subprocess.run(["pwsh", "-NoProfile", "-Command", command],
                            env=env, capture_output=True, text=True)
    assert {p.name for p in (dumps / "symbols").iterdir()} == {
        "mssqlodbc.dll", "mssqlodbc.pdb", "smoke_test.exe", "smoke_test.pdb"
    }
    if exit_code or filter_tests:
        assert result.returncode != 0
        expected = "Parity check FAILED" if exit_code else "No tests were executed"
        assert expected in result.stdout + result.stderr
        return
    assert result.returncode == 0, result.stdout + result.stderr
    assert "MT profile: weekly (threads=8 iterations=20" in result.stdout
    for leg in ("mssql-odbc", "msodbcsql"):
        junit = (consumer / "build" / f"junit-{leg}.xml").read_text(encoding="utf-8")
        assert 'name="smoke_test_mt"' in junit
        assert 'name="smoke_test"' not in junit
        assert 'name="nested_test"' not in junit


@pytest.mark.skipif(shutil.which("pwsh") is None, reason="needs pwsh")
@pytest.mark.parametrize(
    ("args", "error"),
    [
        (["-BuildOnly"], "-BuildOnly and -OutDir"),
        (["-OutDir", "unused"], "-BuildOnly and -OutDir"),
        (["-BuildOnly", "-SkipBuild"], "-BuildOnly cannot be combined"),
        (["-BuildOnly", "-Release", "-OutDir", "unused"],
         "-BuildOnly cannot be combined with -Release"),
        (["-SkipBuild", "-Coverage"], "-SkipBuild cannot be combined"),
        (["-SkipBuild", "-Release"], "-SkipBuild cannot be combined with -Release"),
        (["-BuildJobs", "0"], "BuildJobs"),
        (["-TestJobs", "0"], "TestJobs"),
        (["-TestJobs", "65"], "TestJobs"),
    ],
)
def test_windows_e2e_rejects_incompatible_build_options(args, error):
    result = subprocess.run(
        ["pwsh", "-NoProfile", "-File", str(_WINDOWS_E2E), *args],
        capture_output=True, text=True,
    )
    assert result.returncode != 0
    assert error in result.stderr


@pytest.mark.skipif(
    sys.platform != "win32" or shutil.which("powershell.exe") is None,
    reason="needs Windows PowerShell",
)
def test_windows_build_only_rejects_legacy_powershell_before_building(tmp_path):
    script = str(_WINDOWS_E2E).replace("'", "''")
    drop = str(tmp_path / "drop").replace("'", "''")
    command = (
        "function cargo { throw 'Unexpected build' }; "
        f"& '{script}' -BuildOnly -OutDir '{drop}'"
    )
    result = subprocess.run(
        ["powershell.exe", "-NoProfile", "-Command", command],
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode != 0
    assert "-BuildOnly requires PowerShell 7 or later" in result.stderr
    assert "Unexpected build" not in result.stderr
    assert not (tmp_path / "drop").exists()


def test_windows_stress_groups_cover_current_concurrent_suites(windows_stress_job):
    e2e = _ROOT / "mssql-odbc" / "tests" / "e2e"
    concurrent = {
        f"{source.stem}_mt"
        for source in (e2e / "tests").rglob("*.cpp")
        if re.search(r"^ODBC_TEST_F(_MODES)?\(", source.read_text(encoding="utf-8"), re.M)
    }
    assert concurrent
    for name, group in windows_stress_job["strategy"]["matrix"].items():
        selected = {
            suite for suite in concurrent
            if (not group["filterTests"] or re.search(group["filterTests"], suite))
            and (not group["excludeTests"] or not re.search(group["excludeTests"], suite))
        }
        assert selected, f"{name} selects no concurrent suites"


@pytest.mark.skipif(shutil.which("ctest") is None, reason="CTest is required")
def test_windows_stress_ctest_groups_are_exhaustive_and_disjoint(tmp_path, windows_stress_job):
    cmake = (_ROOT / "mssql-odbc" / "tests" / "e2e" / "CMakeLists.txt").read_text(
        encoding="utf-8"
    )
    # Model every suite as converted, including ones not converted yet.
    suites = set(re.findall(r"^add_odbc_(?:direct_load_|mt_only_)?test\((\w+)", cmake, re.M))
    assert {"handle_lifecycle_test", "fault_recovery_test"} <= suites
    suites.add("future_suite_test")
    entries = {f"{suite}_mt" for suite in suites}
    testfile = tmp_path / "CTestTestfile.cmake"
    testfile.write_text(
        "\n".join(
            f'add_test("{suite}" "unused")\n'
            f'add_test("{suite}_mt" "unused")\n'
            f'set_tests_properties("{suite}_mt" PROPERTIES LABELS "mt")'
            for suite in sorted(suites)
        ),
        encoding="utf-8",
    )
    seen = set()
    for name, group in windows_stress_job["strategy"]["matrix"].items():
        args = [shutil.which("ctest"), "--show-only=json-v1", "-L", "mt"]
        if group["filterTests"]:
            args += ["-R", group["filterTests"]]
        if group["excludeTests"]:
            args += ["-E", group["excludeTests"]]
        result = subprocess.run(args, cwd=tmp_path, capture_output=True, text=True, timeout=30)
        assert result.returncode == 0, result.stdout + result.stderr
        selected = {test["name"] for test in json.loads(result.stdout)["tests"]}
        assert selected, f"{name} selects no suites"
        assert not seen & selected, f"{name} duplicates {seen & selected}"
        seen.update(selected)
    assert seen == entries


def test_linux_stress_rows_run_the_windows_suite_groups(stress_pipeline, windows_stress_job):
    windows = {
        group["suiteGroup"]: (group["filterTests"], group["excludeTests"])
        for group in windows_stress_job["strategy"]["matrix"].values()
    }
    linux = next(
        stage for stage in stress_pipeline["stages"] if stage["stage"] == "Stress_Linux"
    )
    for job in linux["jobs"]:
        params = job["parameters"]
        # Four rows publish under one job, so their titles need the row name.
        assert params["testRunTitleWithRow"] is True
        groups = {
            row.rsplit("_", 1)[1]: (values.get("filterTests", ""),
                                    values.get("excludeTests", ""))
            for row, values in resolve_matrix(stress_pipeline, params["matrix"]).items()
        }
        assert groups == windows
    template = (_TEMPLATES / "test-matrix-odbc-template.yml").read_text(encoding="utf-8")
    assert '-e "ODBC_E2E_FILTER=${FILTERTESTS:-}"' in template
    assert '-e "ODBC_E2E_EXCLUDE=${EXCLUDETESTS:-}"' in template
    for entry in ("odbc-e2e-deb.sh", "odbc-e2e-alpine.sh"):
        script = (_ROOT / "scripts" / "dockerentry" / entry).read_text(encoding="utf-8")
        assert '--filter="${ODBC_E2E_FILTER:-}" --exclude="${ODBC_E2E_EXCLUDE:-}"' in script


def test_windows_stress_results_and_artifacts_are_group_scoped(windows_stress_job):
    def artifacts(steps):
        for step in steps:
            if step.get("task") == "PublishPipelineArtifact@1":
                yield step["inputs"]["artifact"]
            for key, value in step.items():
                if key.startswith("${{ if "):
                    yield from artifacts(value)

    names = list(artifacts(windows_stress_job["steps"]))
    assert len(names) == 3
    assert len(set(names)) == len(names)
    for name in names:
        assert "$(suiteGroup)" in name
        assert "$(System.JobAttempt)" in name
    results = [
        step for step in windows_stress_job["steps"]
        if step.get("task") == "PublishTestResults@2"
    ]
    assert len(results) == 2
    for step in results:
        assert "$(suiteGroup)" in step["inputs"]["testRunTitle"]
        assert step["condition"] == "succeededOrFailed()"


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("profile", "threads", "iterations"),
    [("pr", "2", "1"), ("weekly", "16", "25")],
)
@pytest.mark.parametrize(
    ("override", "expected"),
    [
        ("unset MSSQL_ODBC_MT_SKIP_MODES", "SharedStmt"),
        ("export MSSQL_ODBC_MT_SKIP_MODES=''", "SharedStmt"),
        ("export MSSQL_ODBC_MT_SKIP_MODES=none", "none"),
        ("export MSSQL_ODBC_MT_SKIP_MODES=SharedEnv,SharedDbc", "SharedEnv,SharedDbc"),
    ],
)
def test_unix_odbc_profiles_skip_shared_stmt(tmp_path, profile, threads, iterations,
                                           override, expected):
    runner = (_ROOT / "mssql-odbc" / "tests" / "e2e" / "run_e2e.sh").read_text(
        encoding="utf-8"
    )
    function = re.search(r"^apply_mt_profile\(\) \{\n.*?^\}", runner, re.M | re.S)
    assert function, "apply_mt_profile not found"
    script = f"""
set -euo pipefail
unset MSSQL_ODBC_MT_THREADS MSSQL_ODBC_MT_ITERS MSSQL_ODBC_MT_GDB ODBC_E2E_CONCURRENT
{override}
MT_PROFILE={profile}
RETRIES=0
CTEST_ARGS=()
MS_LEG_ENV=()
{function.group()}
apply_mt_profile
bash -c 'printf "rust:%s:%s:%s\\n" "$MSSQL_ODBC_MT_SKIP_MODES" \
"${{MSSQL_ODBC_MT_THREADS:-2}}" "${{MSSQL_ODBC_MT_ITERS:-1}}"'
env ${{MS_LEG_ENV[@]+"${{MS_LEG_ENV[@]}}"}} \
bash -c 'printf "reference:%s:%s:%s\\n" "$MSSQL_ODBC_MT_SKIP_MODES" \
"${{MSSQL_ODBC_MT_THREADS:-2}}" "${{MSSQL_ODBC_MT_ITERS:-1}}"'
printf "concurrent:%s\\n" "${{ODBC_E2E_CONCURRENT:-}}"
"""
    script_path = tmp_path / "profile.sh"
    script_path.write_text(script, encoding="utf-8", newline="\n")
    result = subprocess.run(
        [_BASH, script_path.name], cwd=tmp_path, capture_output=True, text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert f"rust:{expected}:{threads}:{iterations}" in result.stdout.splitlines()
    assert f"reference:{expected}:2:1" in result.stdout.splitlines()
    # Unix builds compile the <name>_mt entries only for the stress profiles.
    concurrent = "" if profile == "pr" else "ON"
    assert f"concurrent:{concurrent}" in result.stdout.splitlines()


@pytest.mark.parametrize(
    "selector",
    [
        "scripts/test_bump_released_versions.py",
        "scripts/test_bump_mssql_python_release.py",
        "scripts/test_validation_pipeline.py",
        "scripts/test_perf_lab_runner.py",
        "scripts/test_github_frontmatter.py",
        "scripts/test_protocol_docs.py",
    ],
)
def test_pipeline_tests_run_in_shared_validation(selector):
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    windows = next(job for job in build["jobs"] if job.get("job") == "Build_Windows")
    step = next(
        step for step in windows["steps"]
        if step.get("displayName") == "Unit test packaging scripts and pipeline configuration"
    )
    command = next(line for line in step["pwsh"].splitlines() if "python -m pytest" in line)
    assert selector in command.split()
    assert step.get("condition", "succeeded()") == "succeeded()"
    assert not step.get("continueOnError", False)


def test_pipeline_diagnostics_run_with_bash_in_shared_validation():
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    linux = next(job for job in build["jobs"] if job.get("job") == "Build_Linux")
    step = next(s for s in linux["steps"] if s.get("displayName") == "Unit test Bash pipeline scripts")
    command = next(line for line in step["bash"].splitlines() if "-m pytest" in line)
    assert "scripts/test_pipeline_diagnostics.py" in command.split()
    windows = next(job for job in build["jobs"] if job.get("job") == "Build_Windows")
    step = next(s for s in windows["steps"] if s.get("displayName") == "Unit test packaging scripts and pipeline configuration")
    assert "scripts/test_pipeline_diagnostics.py" not in step["pwsh"].split()


@pytest.mark.skipif(shutil.which("pwsh") is None, reason="needs pwsh")
@pytest.mark.parametrize("script_exit", [0, 1])
def test_node_install_step_exits_before_task_lastexitcode_check(tmp_path, script_exit):
    stages = load_template("validation-stages.yml")["stages"]
    steps = [
        step
        for stage in stages
        for job in stage.get("jobs", [])
        for step in job.get("steps", [])
        if step.get("displayName") == "Install Node.js to agent externals folder"
    ]
    assert steps
    (tmp_path / "scripts").mkdir()
    (tmp_path / "scripts" / "install-nodejs-to-agent.ps1").write_text(
        f"Write-Host installed\nexit {script_exit}\n", encoding="utf-8"
    )
    for step in steps:
        # The PowerShell task appends its LASTEXITCODE check to the inline
        # script and dot-sources the result.
        inline = tmp_path / "inline.ps1"
        inline.write_text(
            step["pwsh"] + "\nWrite-Host 'task check reached'\nexit 7\n", encoding="utf-8"
        )
        result = subprocess.run(
            ["pwsh", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", f". '{inline}'"],
            cwd=tmp_path, capture_output=True, text=True,
        )
        assert "installed" in result.stdout
        assert "task check reached" not in result.stdout
        assert result.returncode == script_exit, result.stdout + result.stderr


def test_windows_validation_has_room_for_driver_test_suite():
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    windows = next(job for job in build["jobs"] if job.get("job") == "Build_Windows")
    assert windows["timeoutInMinutes"] == 90


def test_release_automation_bash_oracles_run_on_linux():
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    linux = next(job for job in build["jobs"] if job.get("job") == "Build_Linux")
    step = next(
        step
        for step in linux["steps"]
        if step.get("displayName") == "Test release automation Bash oracles"
    )
    command = step["bash"]
    assert "test_required_bash_oracles_have_usable_bash" in command
    assert "test_pipeline_token_extraction_finds_the_repo_scoped_key" in command
    assert "test_cadence_guard_selects_the_first_and_third_tuesday" in command
    assert "test_worker_token_extraction_finds_the_repo_scoped_key" in command
    assert step["env"]["REQUIRE_BASH_ORACLES"] == "1"
    assert not step.get("continueOnError", False)


@pytest.mark.parametrize(
    ("service", "ports"),
    [
        ("dc", ["8053:53/tcp", "8053:53/udp", "8888:88/tcp", "8888:88/udp",
                "8389:389", "8636:636"]),
        ("mssql", ["1433:1433"]),
    ],
)
def test_kerberos_matrix_preserves_ports_on_loopback(service, ports):
    compose = yaml.safe_load(
        (_ROOT / "kerberos-test" / "docker-compose-matrix.yml").read_text(encoding="utf-8")
    )
    assert compose["services"][service]["ports"] == [
        f"127.0.0.1:{port}" for port in ports
    ]


def test_kerberos_matrix_only_publishes_infrastructure_on_loopback():
    compose = yaml.safe_load(
        (_ROOT / "kerberos-test" / "docker-compose-matrix.yml").read_text(encoding="utf-8")
    )
    published = {
        name: service["ports"]
        for name, service in compose["services"].items() if service.get("ports")
    }
    assert set(published) == {"dc", "mssql"}
    for service, ports in published.items():
        for port in ports:
            assert isinstance(port, str) and port.startswith("127.0.0.1:"), (service, port)


@pytest.mark.parametrize(
    ("job_name", "architecture"), [("Build_Linux", "x64"), ("Build_Linux_ARM", "ARM64")]
)
def test_linux_jobs_keep_glibc_and_alpine_builds(job_name, architecture):
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    job = next(job for job in build["jobs"] if job.get("job") == job_name)
    templates = {step["template"]: step for step in job["steps"] if "template" in step}
    container = templates["build-template-container.yml"]
    alpine = templates["build-template-alpine.yml"]
    assert container["parameters"]["architecture"] == architecture
    assert "condition" not in container
    assert "condition" not in alpine
    assert job["steps"].index(container) < job["steps"].index(alpine)


@pytest.mark.parametrize(
    ("template", "archive"),
    [
        ("build-template-container.yml", "tdslib-nextest.tar.zst"),
        ("build-template-alpine.yml", "tdslib-nextest-musl.tar.zst"),
    ],
)
def test_only_nextest_archives_are_staged_on_non_pr_runs(template, archive):
    steps = load_template(template)["steps"]
    staging = [
        step for step in steps if "$(Build.ArtifactStagingDirectory)" in str(step)
    ]
    copies = [step for step in staging if step.get("task") != "PublishBuildArtifacts@1"]
    assert len(copies) == 1
    copy = copies[0]
    assert copy["condition"] == _NON_PR
    assert "cp " in copy["script"]
    assert archive in copy["script"]
    assert "$(Build.ArtifactStagingDirectory)" in copy["script"]
    assert "docker-cargo-run.sh" not in copy["script"]


def test_linux_drop_publication_is_non_pr_only():
    steps = load_template("build-template-alpine.yml")["steps"]
    publishes = [step for step in steps if step.get("task") == "PublishBuildArtifacts@1"]
    assert len(publishes) == 1
    assert publishes[0]["condition"] == _NON_PR
    assert publishes[0]["inputs"] == {
        "PathtoPublish": "$(Build.ArtifactStagingDirectory)",
        "ArtifactName": "$(System.PhaseName)",
        "publishLocation": "Container",
    }


_MACOS_REMOTE = "${{ if eq(parameters.macOSRemoteSql, true) }}"
_PYTHON_REMOTE = "${{ if eq(parameters.remoteSql, true) }}"
_ELSE = "${{ else }}"


def _macos_branch(entries, selector, remote):
    steps = []
    for entry in entries:
        if len(entry) == 1 and (selector in entry or _ELSE in entry):
            steps.extend(entry.get(selector if remote else _ELSE, []))
        else:
            steps.append(entry)
    return steps


def test_macos_keys_run_in_build_job_without_sql_setup_or_coverage():
    build = next(s for s in load_template("validation-stages.yml")["stages"] if s["stage"] == "Build")
    for remote in (False, True):
        jobs = {job["job"]: job for job in _macos_branch(build["jobs"], _MACOS_REMOTE, remote) if "job" in job}
        mac = jobs["Build_MacOS"]
        params = next(step["parameters"] for step in mac["steps"] if step.get("template") == "build-template.yml")
        assert params["runSqlPoolKeyTests"] is True
        assert params["enableTests"] is False
        assert "dependsOn" not in mac
        assert all(step.get("template") != "sql-setup-template.yml" for step in mac["steps"])
        windows = next(step["parameters"] for step in jobs["Build_Windows"]["steps"] if step.get("template") == "build-template.yml")
        assert windows["runSqlPoolKeyTests"] is True
        if remote:
            sql = next(step["parameters"] for step in jobs["Test_MacOS"]["steps"] if step.get("template") == "build-template.yml")
            assert not sql.get("runSqlPoolKeyTests")
        else:
            assert "Test_MacOS" not in jobs

    steps = load_template("build-template.yml")["steps"]
    keys_only = (
        "${{ if and(eq(parameters.osType, 'MacOS'), eq(parameters.enableTests, false), "
        "eq(parameters.runSqlPoolKeyTests, true)) }}"
    )
    install, = next(step[keys_only] for step in steps if keys_only in step)
    assert install["script"] == "./.pipeline/scripts/install-coverage-tools-macos.sh --nextest-only"
    assert "condition" not in install
    key_steps = _macos_branch(steps, "${{ if eq(parameters.runSqlPoolKeyTests, true) }}", True)
    run = next(step for step in key_steps if "run-sql-pool-keys.py" in step.get("script", ""))
    assert not run.get("env")


def test_recovery_auth_contracts_run_in_existing_platform_jobs():
    build = next(s for s in load_template("validation-stages.yml")["stages"] if s["stage"] == "Build")
    for remote, expected in (
        (False, {"Build_Linux", "Build_Windows"}),
        (True, {"Build_Linux", "Build_Windows", "Test_MacOS"}),
    ):
        assert {
            job["job"]
            for job in _macos_branch(build["jobs"], _MACOS_REMOTE, remote)
            for step in job.get("steps", [])
            if step.get("parameters", {}).get("runRecoveryAuthTests")
        } == expected

    for name, condition in (
        ("build-template.yml", "succeededOrFailed()"),
        ("build-template-container.yml", "and(succeededOrFailed(), ne(variables['Build.Reason'], 'PullRequest'))"),
    ):
        steps = _macos_branch(load_template(name)["steps"], "${{ if eq(parameters.runRecoveryAuthTests, true) }}", True)
        assert any("run_recovery_auth_tests.py" in str(step) for step in steps)
        publish = next(
            step for step in steps
            if step.get("task") == "PublishTestResults@2"
            and "recovery-auth-junit.xml" in step["inputs"]["testResultsFiles"]
        )
        assert publish["condition"] == condition
        assert publish["inputs"]["failTaskOnFailedTests"] is True
        assert publish["inputs"]["failTaskOnMissingResultsFile"] is True


def test_native_recovery_auth_retries_python_install_only():
    recovery = "${{ if eq(parameters.runRecoveryAuthTests, true) }}"
    use_task = "${{ if eq(parameters.usePythonVersionTask, true) }}"
    steps = next(group[recovery] for group in load_template("build-template.yml")["steps"] if recovery in group)
    install, = next(group[use_task] for group in steps if use_task in group)
    assert install["task"] == "UsePythonVersion@0"
    assert install["inputs"] == {"versionSpec": "3.13", "addToPath": True}
    assert install["retryCountOnTaskFailure"] == 2
    assert not install.get("continueOnError")
    run = next(step for step in steps if "run_recovery_auth_tests.py" in step.get("pwsh", ""))
    assert "retryCountOnTaskFailure" not in run


@pytest.mark.parametrize("aces", [False, True])
def test_native_recovery_auth_uses_selected_python(tmp_path, aces):
    pwsh = shutil.which("pwsh")
    if not pwsh:
        pytest.skip("PowerShell is required")
    selector = "${{ if eq(parameters.runRecoveryAuthTests, true) }}"
    steps = next(group[selector] for group in load_template("build-template.yml")["steps"] if selector in group)
    run = next(step["pwsh"] for step in steps if "run_recovery_auth_tests.py" in step.get("pwsh", ""))
    run = run.replace("${{ lower(parameters.usePythonVersionTask) }}", str(not aces).lower())
    interpreter = tmp_path / "venv python.ps1"
    interpreter.write_text("Write-Output \"venv:$args\"\nexit 0\n", encoding="utf-8")
    script = "function python { Write-Output \"host:$args\"; $global:LASTEXITCODE = 0 }\n" + run
    result = subprocess.run(
        [pwsh, "-NoProfile", "-NonInteractive", "-Command", script],
        cwd=tmp_path, env={**os.environ, "ACES_PYTHON": str(interpreter)},
        capture_output=True, text=True,
    )
    assert result.returncode == 0, result.stderr
    python = "venv" if aces else "host"
    assert result.stdout.strip() == f"{python}:.pipeline/scripts/run_recovery_auth_tests.py"


def test_native_pool_validation_runs_after_sql_ready_and_reports_both_runs():
    selector = "${{ if eq(parameters.enableTests, true) }}"
    steps = [
        step
        for group in load_template("build-template.yml")["steps"]
        for step in group.get(selector, [])
    ]
    run = next(
        step for step in steps if isinstance(step, dict)
        and step.get("displayName") == "Run pool contracts, stack regression and live SQL tests (mssql-py-core)"
    )
    assert steps.index(run) > steps.index("${{ parameters.beforeTestSteps }}")
    command = run["script"]
    assert command.startswith("cargo fetch && cargo nextest run --frozen ")
    assert '--lib -E "test(pool::)" --profile ci' in command
    assert ' && cargo nextest run --frozen --test pool_sql -E "test(live_) | test(mock_recovery_keeps)" --run-ignored all --profile pool-sql' in command
    assert run["workingDirectory"] == "$(Build.SourcesDirectory)/mssql-py-core"
    assert run[_ELSE]["condition"] == _PR
    assert run[_PYTHON_REMOTE]["condition"] == "succeeded()"
    assert run["env"] == {
        "SQL_PASSWORD": "$(SQL_PASSWORD)",
        "DB_USERNAME": "sa",
        "TRUST_SERVER_CERTIFICATE": "true",
        "${{ if eq(parameters.runSqlPoolKeyTests, true) }}": {"PYO3_PYTHON": "$(POOL_KEY_PYTHON)"},
        _ELSE: {"DB_HOST": "localhost", "DB_PORT": "1433"},
        _PYTHON_REMOTE: {"DB_HOST": "$(DB_HOST)", "DB_PORT": "$(DB_PORT)"},
    }
    publish = next(
        step for step in steps if isinstance(step, dict)
        and step.get("displayName") == "Publish pool test results (mssql-py-core)"
    )
    assert steps.index(publish) > steps.index(run)
    assert publish[_ELSE]["condition"] == _PR.replace("succeeded()", "succeededOrFailed()")
    assert publish[_PYTHON_REMOTE]["condition"] == "succeededOrFailed()"
    assert publish["inputs"]["failTaskOnFailedTests"] is True
    for profile in ("ci", "pool-sql"):
        assert f"/target/nextest/{profile}/junit.xml" in publish["inputs"]["testResultsFiles"]


def test_windows_and_macos_run_python_lifecycle_tests():
    build = next(s for s in load_template("validation-stages.yml")["stages"] if s["stage"] == "Build")
    for remote, name in ((False, "Build_Windows"), (True, "Test_MacOS")):
        job = next(job for job in _macos_branch(build["jobs"], _MACOS_REMOTE, remote) if job.get("job") == name)
        steps = job["steps"]
        params = next(step["parameters"] for step in steps if step.get("template") == "build-template.yml")
        assert params["runRecoveryAuthTests"] is True
        assert params["includePythonLifecycleTests"] is True
        assert params.get("remoteSql", False) is remote
        assert all("maturin develop" not in step.get("script", step.get("pwsh", "")) for step in steps)

    selector = "${{ if eq(parameters.runRecoveryAuthTests, true) }}"
    steps = next(group[selector] for group in load_template("build-template.yml")["steps"] if selector in group)
    run = next(step for step in steps if "run_recovery_auth_tests.py" in step.get("pwsh", ""))
    pr_lifecycle = (
        "${{ if and(eq(parameters.includePythonLifecycleTests, true), "
        "eq(variables['Build.Reason'], 'PullRequest')) }}"
    )
    remote_lifecycle = (
        "${{ elseif and(eq(parameters.includePythonLifecycleTests, true), "
        "eq(parameters.remoteSql, true)) }}"
    )
    env = {"RUN_PLATFORM_LIFECYCLE_TESTS": "true", "LIFECYCLE_SQL_PASSWORD": "$(SQL_PASSWORD)"}
    assert run[pr_lifecycle]["env"] == env
    assert run[remote_lifecycle]["env"] == {**env, "LIFECYCLE_SQL_SERVER": "$(DB_HOST),$(DB_PORT)"}
    assert "env" not in run
    assert "env" not in run[_ELSE]
    assert run["${{ if eq(parameters.osType, 'Windows') }}"] == {"timeoutInMinutes": 20}
    assert "timeoutInMinutes" not in run
    selector = "${{ if eq(parameters.includePythonLifecycleTests, true) }}"
    publication = next(group for group in steps if selector in group)
    assert steps.index(run) < steps.index(publication)
    publish, = publication[selector]
    assert publish["task"] == "PublishTestResults@2"
    assert publish[_ELSE]["condition"] == _PR.replace("succeeded()", "succeededOrFailed()")
    assert publish[_PYTHON_REMOTE]["condition"] == "succeededOrFailed()"
    assert publish["inputs"] == {
        "testResultsFormat": "JUnit",
        "testResultsFiles": "$(Build.SourcesDirectory)/mssql-py-core/pytest-platform-lifecycle-results.xml",
        "testRunTitle": "$(System.PhaseName)-PythonLifecycle",
        "failTaskOnFailedTests": True,
        "failTaskOnMissingResultsFile": False,
    }


def test_obsolete_mssql_python_linux_build_is_removed():
    stages = load_template("validation-stages.yml")["stages"]
    stage = next(stage for stage in stages if stage["stage"] == "Build_mssql_python")
    jobs = {
        job["job"]: job
        for job in _macos_branch(stage["jobs"], _MACOS_REMOTE, False)
    }
    assert "Build_mssql_python_Linux" not in jobs
    assert jobs["Build_mssql_python_MacOS"]["steps"] == [
        {
            "template": "test-mssql-python-macos-template.yml",
            _MACOS_REMOTE: {"parameters": {"remoteSql": True}},
            _ELSE: {"parameters": {"pythonArchitecture": "arm64"}},
        }
    ]
    assert jobs["Test_mssql_python_on_mssql_odbc"]["steps"] == [
        {"template": "test-mssql-python-odbc-template.yml"}
    ]
    removed_template = "test-mssql-python-template.yml"
    assert not (_TEMPLATES / removed_template).exists()
    for path in _TEMPLATES.glob("*.yml"):
        assert removed_template not in path.read_text(encoding="utf-8"), path.name


def test_macos_remote_sql_wires_the_host_signer_and_consumer():
    stages = load_template("validation-stages.yml")["stages"]
    stage = next(stage for stage in stages if stage["stage"] == "Build_mssql_python")
    jobs = _macos_branch(stage["jobs"], _MACOS_REMOTE, True)
    named = {job["job"]: job for job in jobs if "job" in job}
    host = next(job["parameters"] for job in jobs if job.get("template") == "sql-host-template.yml")
    signer = next(job["parameters"] for job in jobs if job.get("template") == "vpn-signer-template.yml")
    [consumer] = host["expectedConsumers"]
    job, attempt = consumer["job"].split(".")
    assert attempt == "__default"
    [step] = named[job]["steps"]
    assert step[_MACOS_REMOTE]["parameters"]["remoteSql"] is True
    steps = _macos_branch(load_template(step["template"])["steps"], _PYTHON_REMOTE, True)
    phases = [step["parameters"] for step in steps if step.get("template") == "macos-vpn-template.yml"]
    assert [phase["phase"] for phase in phases] == ["request", "connect", "teardown"]
    assert phases[1]["sqlInstanceId"] == host["instanceId"]
    tests = next(step for step in steps if step.get("displayName") == "Run mssql-python tests")
    ready = "eq(variables['mssqlPythonReady'], 'true')"
    assert phases[1]["connectCondition"] == tests["condition"] == f"and(succeeded(), {ready})"
    results = next(step for step in steps if step.get("displayName") == "Publish mssql-python macOS test results")
    assert results["task"] == "PublishTestResults@2"
    assert results["condition"] == f"and(succeededOrFailed(), {ready})"
    assert results["inputs"]["testResultsFiles"] == "**/pytest-mssql-python-macos-results.xml"
    assert results["inputs"]["failTaskOnMissingResultsFile"] is True
    assert steps.index(tests) < steps.index(results)
    for phase in phases:
        assert phase["sentinelName"] == consumer["sentinel"] == signer["consumerSentinel"]
        assert phase["clientId"] == signer["clientId"]
    vpn_steps = load_template("macos-vpn-template.yml")["steps"]
    [endpoint, connect] = next(
        entry["${{ if eq(parameters.phase, 'connect') }}"]
        for entry in vpn_steps if "${{ if eq(parameters.phase, 'connect') }}" in entry
    )
    assert endpoint["condition"] == connect["condition"] == "${{ parameters.connectCondition }}"
    [disconnect, stage, publish] = next(
        entry["${{ if eq(parameters.phase, 'teardown') }}"]
        for entry in vpn_steps
        if "${{ if eq(parameters.phase, 'teardown') }}" in entry
    )
    assert disconnect["script"] == "bash .pipeline/scripts/vpn/disconnect.sh"
    [request] = next(
        entry["${{ if eq(parameters.phase, 'request') }}"]
        for entry in vpn_steps if "${{ if eq(parameters.phase, 'request') }}" in entry
    )
    for step in (request, connect, disconnect):
        assert step["env"]["VPN_KEY_DIR"] == (
            "$(Agent.TempDirectory)/vpn-client-$(Build.BuildId)-$(System.JobId)-$(System.JobAttempt)"
        )
    assert publish["task"] == "PublishPipelineArtifact@1"
    assert [step["condition"] for step in (disconnect, stage, publish)] == ["always()"] * 3


def test_aces_sql_endpoint_step_covers_discovery_and_credential_waits():
    selector = "${{ if eq(parameters.phase, 'connect') }}"
    steps = next(group[selector] for group in load_template("macos-vpn-template.yml")["steps"] if selector in group)
    endpoint = next(step for step in steps if step["script"] == "bash .pipeline/scripts/sql-host/poll-for-endpoint.sh")
    script = (_ROOT / ".pipeline" / "scripts" / "sql-host" / "poll-for-endpoint.sh").read_text(encoding="utf-8")
    credential_default = re.search(r"\$\{CREDENTIAL_WAIT_SECONDS:-(\d+)\}", script)[1]
    discovery = int(endpoint["env"]["MAX_WAIT_SECONDS"])
    assert discovery >= 3300
    wait = discovery + int(endpoint["env"].get("CREDENTIAL_WAIT_SECONDS", credential_default))
    assert endpoint["timeoutInMinutes"] * 60 > wait


def test_aces_vpn_is_not_selected_for_pr_or_public_validation():
    parameters = load_template("validation-stages.yml")["parameters"]
    remote = next(parameter for parameter in parameters if parameter["name"] == "macOSRemoteSql")
    assert remote["default"] is False

    def stage_parameters(entrypoint):
        pipeline = yaml.safe_load((_ROOT / ".pipeline" / entrypoint).read_text(encoding="utf-8"))
        return next(
            stage["parameters"] for stage in pipeline["stages"]
            if stage.get("template") == "templates/validation-stages.yml"
        )

    validation = stage_parameters("validation-pipeline.yml")
    assert "macOSRemoteSql" not in validation
    assert "macOSRemoteSql" not in validation["${{ if eq(variables['System.TeamProject'], 'public') }}"]
    internal = validation[_ELSE]
    assert "macOSRemoteSql" not in internal
    assert internal["${{ if ne(variables['Build.Reason'], 'PullRequest') }}"]["macOSRemoteSql"] is True
    assert stage_parameters("validation-pipeline-ci.yml")["macOSRemoteSql"] is True


@pytest.mark.parametrize("stage_name", ["Build", "Build_mssql_python"])
def test_aces_macos_producers_cover_queue_and_job_budgets(stage_name):
    stages = load_template("validation-stages.yml")["stages"]
    stage = next(stage for stage in stages if stage["stage"] == stage_name)
    jobs = _macos_branch(stage["jobs"], _MACOS_REMOTE, True)
    signer = next(job["parameters"] for job in jobs if job.get("template") == "vpn-signer-template.yml")
    consumer = next(job for job in jobs if job.get("job") == signer["consumerJob"].split(".")[0])
    host = next(job["parameters"] for job in jobs
                if job.get("template") == "sql-host-template.yml"
                and any(peer["job"] == signer["consumerJob"] for peer in job["parameters"]["expectedConsumers"]))
    def job_timeout(template, passed_parameters):
        [job] = template["jobs"]
        timeout = job["timeoutInMinutes"]
        if isinstance(timeout, int):
            return timeout
        name = re.fullmatch(r"\$\{\{ parameters\.(\w+) \}\}", timeout)[1]
        default = next(p["default"] for p in template["parameters"] if p["name"] == name)
        return passed_parameters.get(name, default)

    sql_template = load_template("sql-host-template.yml")
    signer_template = load_template("vpn-signer-template.yml")
    [signer_job] = signer_template["jobs"]
    wait = next(step for step in signer_job["steps"] if step.get("displayName") == "Wait for VPN CSR")
    watch = next(step for step in signer_job["steps"] if step.get("displayName") == "Wait for the macOS job")
    signer_script = (_ROOT / ".pipeline" / "scripts" / "vpn" / "sign-csr.sh").read_text(encoding="utf-8")
    default_csr_wait = re.search(r"\$\{CSR_WAIT_SECONDS:-(\d+)\}", signer_script)[1]
    queue_seconds = int(wait["env"].get("CSR_WAIT_SECONDS", default_csr_wait))
    # Build 205060 published the CSR up to 164 minutes after signer startup.
    assert queue_seconds > 164 * 60

    consumer_minutes = consumer["timeoutInMinutes"]
    assert host["maxLifetimeMinutes"] * 60 >= queue_seconds + (consumer_minutes + 5) * 60
    assert job_timeout(sql_template, host) >= host["maxLifetimeMinutes"] + 20
    assert int(watch["env"]["MAX_LIFETIME_MINUTES"]) >= consumer_minutes + 5
    assert job_timeout(signer_template, signer) * 60 >= queue_seconds + (consumer_minutes + 20) * 60


def test_aces_jobs_prepare_before_dependencies_and_always_restore_the_openssl_link():
    stages = load_template("validation-stages.yml")["stages"]
    jobs = {
        job["job"]: job
        for stage in stages
        for job in _macos_branch(stage.get("jobs", []), _MACOS_REMOTE, True)
        if "${{ parameters.macOSAcesPool }}" in str(job.get("pool", {}))
    }
    assert {"Build_MacOS", "Test_MacOS", "Build_mssql_python_MacOS"} <= jobs.keys()
    prep = "macos-aces-prep-template.yml"
    cleanup = "macos-aces-cleanup-template.yml"
    fallback_dns = "bash .pipeline/scripts/configure-macos-dns.sh"
    for name, job in jobs.items():
        pool = job["pool"].get(_MACOS_REMOTE, job["pool"])
        assert pool["name"] == "${{ parameters.macOSAcesPool }}", name
        steps = _macos_branch(job["steps"], _MACOS_REMOTE, True)
        if name == "Build_mssql_python_MacOS":
            [step] = steps
            steps = _macos_branch(load_template(step["template"])["steps"], _PYTHON_REMOTE, True)
        templates = [step.get("template") for step in steps]
        assert all(step.get("script") != fallback_dns for step in steps), name
        assert templates.index(prep) < templates.index("install-dependencies.yml"), name
        assert templates[-1] == cleanup, name
        if name == "Test_MacOS":
            # CI-only job with no hosted branch.
            continue
        hosted = _macos_branch(job["steps"], _MACOS_REMOTE, False)
        if name == "Build_mssql_python_MacOS":
            [step] = hosted
            hosted = _macos_branch(load_template(step["template"])["steps"], _PYTHON_REMOTE, False)
        assert not {prep, cleanup}.intersection(step.get("template") for step in hosted), name
        assert hosted[0]["script"] == fallback_dns, name
    [restore] = load_template(cleanup)["steps"]
    assert restore["condition"] == "always()"
    assert restore["script"] == "bash .pipeline/scripts/prepare-macos-aces.sh --restore-openssl"


@pytest.mark.parametrize(
    ("remote", "expected"),
    [
        (False, {"osType": "MacOS"}),
        (True, {"osType": "MacOS", "architecture": "x64", "usePythonVersionTask": False}),
    ],
)
def test_macos_non_pr_wheel_interpreter_matches_agent(remote, expected):
    build = next(stage for stage in load_template("validation-stages.yml")["stages"]
                 if stage["stage"] == "Build")
    job = next(job for job in build["jobs"] if job.get("job") == "Build_MacOS")
    non_pr = "${{ if ne(variables['Build.Reason'], 'PullRequest') }}"
    [wheel] = next(step[non_pr] for step in job["steps"] if non_pr in step)
    assert wheel["template"] == "build-python-wheels-template.yml"
    parameters = wheel["parameters"]
    selected = {
        key: value for key, value in parameters.items()
        if key not in (_MACOS_REMOTE, _ELSE)
    }
    selected.update(parameters[_MACOS_REMOTE if remote else _ELSE])
    if not remote:
        image = job["pool"][_ELSE]["vmImage"]
        image_architecture = "arm64" if image.lower().endswith("-arm64") else "x64"
        assert selected.pop("architecture") == image_architecture, image
    assert selected == expected


def test_macos_wheel_task_passes_only_native_interpreter_architectures():
    selector = "${{ if and(eq(parameters.osType, 'MacOS'), eq(parameters.usePythonVersionTask, true)) }}"
    [steps] = [
        group[selector] for group in load_template("build-python-wheels-template.yml")["steps"]
        if selector in group
    ]
    [task] = [step for step in steps if step.get("task") == "UsePythonVersion@0"]
    assert task["inputs"] == {
        "versionSpec": "${{ parameters.pythonVersions[0] }}",
        "${{ if in(parameters.architecture, 'x64', 'arm64') }}": {
            "architecture": "${{ parameters.architecture }}",
        },
        "addToPath": True,
    }


def test_windows_wheel_retries_only_the_selected_python_install():
    selector = "${{ if eq(parameters.osType, 'Windows') }}"
    steps = next(group[selector] for group in load_template("build-python-wheels-template.yml")["steps"]
                 if selector in group)
    [install] = [step for step in steps if "retryCountOnTaskFailure" in step]
    assert install["task"] == "UsePythonVersion@0"
    assert install["retryCountOnTaskFailure"] == 2
    assert install["inputs"] == {
        "versionSpec": "${{ parameters.pythonVersions[0] }}",
        "architecture": "${{ parameters.architecture }}",
        "addToPath": True,
    }
    assert not install.get("continueOnError")


def test_aces_maturin_install_and_build_select_job_python():
    prep = (_ROOT / ".pipeline" / "scripts" / "prepare-macos-aces.sh").read_text()
    assert 'echo "##vso[task.setvariable variable=ACES_PYTHON]${venv}/bin/python"' in prep
    steps = load_template("build-python-wheels-template.yml")["steps"]
    aces = "${{ if and(eq(parameters.osType, 'MacOS'), eq(parameters.usePythonVersionTask, false)) }}"
    install, = next(group[aces] for group in steps if aces in group)
    assert install["script"].splitlines()[1:3] == [
        '"${ACES_PYTHON:?ACES prep must set the Python interpreter}" -m pip install --quiet maturin',
        '"$ACES_PYTHON" -m maturin --version',
    ]
    mac = "${{ if eq(parameters.osType, 'MacOS') }}"
    build, retag = next(group[mac] for group in steps if mac in group)
    assert 'maturin_cmd=("$python_bin" -m maturin)' in build["script"]
    assert '"${maturin_cmd[@]}" build --release --target universal2-apple-darwin --interpreter "$python_bin" --out "$(ob_outputDirectory)/wheels"' in build["script"].splitlines()
    assert '"$python_bin" -m wheel tags --platform-tag macosx_15_0_universal2 --remove "$whl"' in retag["script"]
    cross_repo = load_template("test-mssql-python-macos-template.yml")["steps"]
    for name, commands in (
        ("Build ddbc_bindings and mssql-py-core", (
            '-m pip install maturin ', '-m maturin build --release -o dist/',
        )),
        ("Install mssql-python packages", (
            '-m pip install --no-deps "${ODBC_WHEELS[0]}"',
            '-m pip install --no-deps -e "$MSSQL_PYTHON_DIR"',
        )),
        ("Verify installed mssql-python runtime", (
            '-m pytest .pipeline/scripts/verify-mssql-python.py -v -s ',
        )),
    ):
        step = next(step for step in cross_repo if step.get("displayName") == name)
        assert step["env"]["MSSQL_PYTHON_BIN"] == (
            "${{ iif(parameters.remoteSql, '$(ACES_PYTHON)', 'python') }}"
        )
        for command in commands:
            assert f'"$MSSQL_PYTHON_BIN" {command}' in step["script"]


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("aces", [False, True])
def test_macos_wheel_builds_select_maturin_with_competing_path_entry(aces):
    wheel_steps = load_template("build-python-wheels-template.yml")["steps"]
    mac = "${{ if eq(parameters.osType, 'MacOS') }}"
    wheel = next(group[mac][0]["script"] for group in wheel_steps if mac in group)
    wheel = wheel.replace("${{ lower(parameters.usePythonVersionTask) }}", str(not aces).lower())
    wheel = wheel.replace("$(ob_outputDirectory)", "/wheel output")
    cross = next(
        step["script"] for step in load_template("test-mssql-python-macos-template.yml")["steps"]
        if step.get("displayName") == "Build ddbc_bindings and mssql-py-core"
    )
    cross_build = next(line for line in cross.splitlines() if "maturin build" in line)
    tools = """\
set -eu
home="$(mktemp -d)"
trap 'rm -rf -- "$home"' EXIT
export HOME="$home"
mkdir -p "$HOME/.local/bin" "$home/venv bin"
printf '#!/bin/sh\\nprintf "PATH maturin: %%s\\\\n" "$*"\\n' > "$HOME/.local/bin/maturin"
printf '#!/bin/sh\\nprintf "venv python: %%s\\\\n" "$*"\\n' > "$home/venv bin/python"
chmod +x "$HOME/.local/bin/maturin" "$home/venv bin/python"
export PATH="$HOME/.local/bin:$PATH"
export ACES_PYTHON="$home/venv bin/python"
python() { printf 'host python: %s\\n' "$*"; }
"""
    cross_env = 'MSSQL_PYTHON_BIN="$ACES_PYTHON"' if aces else "MSSQL_PYTHON_BIN=python"
    result = subprocess.run(
        [_BASH, "-c", f"{tools}{wheel}\n{cross_env}\n{cross_build}"],
        cwd=_ROOT, capture_output=True, text=True,
    )
    assert result.returncode == 0, result.stderr
    builds = [line for line in result.stdout.splitlines() if " build --release " in line]
    cross_args = "build --release -o dist/"
    wheel_args = "build --release --target universal2-apple-darwin --interpreter"
    if aces:
        wheel_build, cross_build = builds
        prefix, interpreter = wheel_build.split(" --interpreter ")
        assert prefix == "venv python: -m maturin build --release --target universal2-apple-darwin"
        assert interpreter.endswith("/venv bin/python --out /wheel output/wheels")
        assert cross_build == f"venv python: -m maturin {cross_args}"
    else:
        assert builds == [
            f"PATH maturin: {wheel_args} python --out /wheel output/wheels",
            f"host python: -m maturin {cross_args}",
        ]


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(("remote", "expected"), [(False, "selected hosted Python"), (True, "job venv Python")])
def test_macos_delegated_native_build_selects_job_python(tmp_path, remote, expected):
    steps = load_template("test-mssql-python-macos-template.yml")["steps"]
    build = next(step["script"] for step in steps if step.get("displayName") == "Build ddbc_bindings and mssql-py-core")
    delegate = build[build.index('echo "=== Building ddbc_bindings ==="'):build.index("# Build and install the local Rust wheel")]
    setup = """\
set -euo pipefail
MSSQL_PYTHON_DIR="$PWD/checkout"
mkdir -p "$MSSQL_PYTHON_DIR/mssql_python/pybind" "$PWD/venv bin" "$PWD/path bin"
printf '#!/bin/sh\\necho job venv Python\\n' > "$PWD/venv bin/python"
printf '#!/bin/sh\\necho selected hosted Python\\n' > "$PWD/path bin/python"
printf '#!/bin/sh\\npython\\n' > "$MSSQL_PYTHON_DIR/mssql_python/pybind/build.sh"
chmod +x "$PWD/venv bin/python" "$PWD/path bin/python"
export PATH="$PWD/path bin:$PATH"
"""
    assignment = 'MSSQL_PYTHON_BIN="$PWD/venv bin/python"' if remote else "MSSQL_PYTHON_BIN=python"
    result = subprocess.run(
        [_BASH, "-c", f"{setup}\n{assignment}\n{delegate}"],
        cwd=tmp_path, capture_output=True, text=True,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.splitlines() == ["=== Building ddbc_bindings ===", expected]


@pytest.mark.parametrize(
    "template",
    ["test-mssql-python-macos-template.yml", "test-mssql-python-odbc-template.yml"],
)
def test_cross_repo_jobs_share_the_pinned_checkout(template):
    steps = load_template(template)["steps"]
    clone = next(step for step in steps if step.get("displayName") == "Clone mssql-python")
    assert "bash .pipeline/scripts/clone-mssql-python.sh" in clone["script"]
    assert "env" not in clone
    assert "continueOnError" not in clone
    text = (_TEMPLATES / template).read_text(encoding="utf-8")
    assert "git clone" not in text
    assert "mssql-python-branch" not in text


def test_macos_docker_setup_only_downloads_toolchain():
    template = load_template("macos-docker-steps.yml")
    assert [parameter["name"] for parameter in template["parameters"]] == ["toolchainVersion"]
    assert all("start-colima-macos.sh" not in str(step) for step in template["steps"])
    assert all("Install and start Colima" not in str(step) for step in template["steps"])


def test_macos_sql_setup_always_starts_in_the_background():
    template = load_template("sql-setup-template.yml")
    assert all(p["name"] != "startMacOSSqlInBackground" for p in template["parameters"])
    background = "${{ if eq(parameters.buildTarget, 'MacOS') }}"
    steps = next(step[background] for step in template["steps"] if background in step)
    docker, start = steps
    assert docker == {"template": "macos-docker-steps.yml"}
    script = start["script"]
    assert (
        'bash .pipeline/scripts/background-step.sh start "$(Agent.TempDirectory)/macos-sql"'
    ) in script
    colima = script.index("start-colima-macos.sh &&")
    assert script.index('PATH="$TOOLCHAIN_DIR/bin:$PATH" bash .pipeline/scripts/'
                        "start-sql-server-macos.sh") > colima
    assert start["env"] == {
        "TOOLCHAIN_DIR": "$(Agent.TempDirectory)/docker-toolchain",
        "SQL_PASSWORD": "$(SQL_PASSWORD)",
    }
    assert start.get("condition", "succeeded()") == "succeeded()"
    assert script.index("macosSqlStarted]true") > colima
    assert (
        'background-step.sh wait \\"$(Agent.TempDirectory)/macos-sql\\" 3300'
    ) in script


def test_macos_colima_budget_allows_a_full_retry():
    def default(script, name):
        text = (_ROOT / ".pipeline" / "scripts" / script).read_text(encoding="utf-8")
        return int(re.search(rf"{name}=\$\{{{name}:-([0-9]+)\}}", text).group(1))

    attempt = default("start-colima-macos.sh", "COLIMA_START_TIMEOUT_SECONDS")
    attempts = default("start-colima-macos.sh", "COLIMA_START_ATTEMPTS")
    colima = default("start-colima-macos.sh", "COLIMA_BUDGET_SECONDS")
    assert attempt >= 900
    assert attempts >= 2
    assert colima >= 2 * attempt + 120


def _background_step(tmp_path, *args, timeout=30):
    script = tmp_path / "background-step.sh"
    if not script.exists():
        shutil.copyfile(_ROOT / ".pipeline" / "scripts" / "background-step.sh", script)
    return subprocess.run(
        [_BASH, script.name, *args], cwd=tmp_path, capture_output=True, text=True,
        timeout=timeout,
    )


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("code", [0, 3])
def test_background_step_replays_output_and_exit_code(tmp_path, code):
    started = _background_step(
        tmp_path, "start", "state", "bash", "-c",
        f'echo "##vso[task.prependpath]/opt/tool"; echo "arg:$0"; exit {code}', "x y",
    )
    assert started.returncode == 0, started.stdout + started.stderr
    assert "Started in the background" in started.stdout
    joined = _background_step(tmp_path, "wait", "state", "20")
    assert joined.returncode == code, joined.stdout + joined.stderr
    lines = joined.stdout.splitlines()
    assert lines[:2] == ["##vso[task.prependpath]/opt/tool", "arg:x y"]
    assert re.fullmatch(
        r"The background command ran for \d+s; this step waited \d+s\.", lines[-1]
    )


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("ignore_term", [False, True])
def test_background_step_timeout_counts_from_start(tmp_path, ignore_term):
    trap = "trap '' TERM; " if ignore_term else ""
    started = _background_step(
        tmp_path, "start", "state", "bash", "-c",
        f'bash -c "{trap}sleep 6; echo escaped > escaped" & wait',
    )
    assert started.returncode == 0, started.stdout + started.stderr
    joined = _background_step(tmp_path, "wait", "state", "1")
    assert joined.returncode == 1
    assert "did not finish within 1s of starting" in joined.stdout
    assert "Could not stop background process group" not in joined.stdout
    time.sleep(5)
    assert not (tmp_path / "escaped").exists()


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("action", ["wait", "stop"])
def test_background_step_stops_nested_run_bounded(tmp_path, action):
    shutil.copyfile(_ROOT / ".pipeline" / "scripts" / "run-bounded.sh",
                    tmp_path / "run-bounded.sh")
    started = _background_step(
        tmp_path, "start", "state", "bash", "-c",
        "set -euo pipefail; . ./run-bounded.sh; run_bounded 60 bash -c "
        "'trap \"\" TERM; echo $$ > child-pid.tmp; mv child-pid.tmp child-pid; "
        "sleep 30; echo escaped > escaped'",
    )
    assert started.returncode == 0, started.stdout + started.stderr
    pid_file = tmp_path / "child-pid"
    deadline = time.monotonic() + 10
    while not pid_file.exists() and time.monotonic() < deadline:
        time.sleep(0.05)
    assert pid_file.exists()
    child_pid = pid_file.read_text(encoding="utf-8").strip()
    assert child_pid.isdecimal()
    args = ("wait", "state", "1") if action == "wait" else ("stop", "state")
    joined = _background_step(tmp_path, *args)
    probe = subprocess.run(
        [_BASH, "-c", 'kill -0 "$1" 2>/dev/null', "_", child_pid],
        capture_output=True, text=True, timeout=10,
    )
    if probe.returncode == 0:
        cleanup = subprocess.run(
            [_BASH, "-c", 'kill -KILL -- "-$1"', "_", child_pid],
            capture_output=True, text=True, timeout=10,
        )
        assert cleanup.returncode == 0, cleanup.stderr
    assert joined.returncode == (1 if action == "wait" else 0), joined.stdout + joined.stderr
    if action == "wait":
        assert "did not finish within 1s of starting" in joined.stdout
    else:
        assert "Stopped background process group" in joined.stdout
    assert probe.returncode != 0, "Nested bounded process survived the timeout"
    assert not (tmp_path / "escaped").exists()


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("exit_code", [0, 7])
@pytest.mark.parametrize("prior_job", [False, True])
def test_run_bounded_preserves_exit_code_and_term_trap(tmp_path, exit_code, prior_job):
    shutil.copyfile(_ROOT / ".pipeline" / "scripts" / "run-bounded.sh",
                    tmp_path / "run-bounded.sh")
    command = (
        "set -euo pipefail; "
        + ('true & wait "$!"; ' if prior_job else "")
        + ". ./run-bounded.sh; trap 'echo prior-trap' TERM; "
        f"if run_bounded 10 bash -c 'exit {exit_code}'; then rc=0; else rc=$?; fi; "
        'kill -TERM "$$"; exit "$rc"'
    )
    result = subprocess.run(
        [_BASH, "-c", command], cwd=tmp_path, capture_output=True, text=True, timeout=20,
    )
    assert result.returncode == exit_code, result.stdout + result.stderr
    assert "prior-trap" in result.stdout.splitlines()


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_run_bounded_still_returns_timeout_status(tmp_path):
    shutil.copyfile(_ROOT / ".pipeline" / "scripts" / "run-bounded.sh",
                    tmp_path / "run-bounded.sh")
    command = (
        "set -euo pipefail; . ./run-bounded.sh; trap 'echo prior-trap' TERM; "
        "if run_bounded 1 sleep 30; then exit 1; else rc=$?; fi; "
        'kill -TERM "$$"; run_bounded 10 true || exit 1; exit "$rc"'
    )
    result = subprocess.run(
        [_BASH, "-c", command], cwd=tmp_path, capture_output=True, text=True, timeout=20,
    )
    assert result.returncode == 124, result.stdout + result.stderr
    assert "prior-trap" in result.stdout.splitlines()


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_run_bounded_counts_elapsed_time_instead_of_poll_iterations(tmp_path):
    shutil.copyfile(_ROOT / ".pipeline" / "scripts" / "run-bounded.sh",
                    tmp_path / "run-bounded.sh")
    result = subprocess.run(
        [_BASH, "-c", """
set -euo pipefail
. ./run-bounded.sh
echo 100 > clock
date() { cat clock; }
sleep() {
  if [ "$1" = 2 ]; then
    echo 200 > clock
    echo poll >> polls
  else
    command sleep 0.1
  fi
}
run_bounded 60 bash -c 'sleep 30'
"""],
        cwd=tmp_path, capture_output=True, text=True, timeout=10,
    )
    assert result.returncode == 124, result.stdout + result.stderr
    assert (tmp_path / "polls").read_text(encoding="utf-8").splitlines() == ["poll"]


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(("sig", "expected_exit"), [("TERM", 143), ("INT", 130), ("HUP", 129)])
def test_run_bounded_stops_process_group_on_signal(tmp_path, sig, expected_exit):
    shutil.copyfile(_ROOT / ".pipeline" / "scripts" / "run-bounded.sh",
                    tmp_path / "run-bounded.sh")
    shell_pid_file = tmp_path / "shell.pid"
    child_pid_file = tmp_path / "child.pid"
    grand_pid_file = tmp_path / "grand.pid"
    command = (
        "set -euo pipefail; "
        'printf "%s\\n" "$$" > shell.pid.tmp; mv shell.pid.tmp shell.pid; '
        'trap \'echo "EXIT_RC=$?"\' EXIT; '
        f"trap 'exit {expected_exit}' {sig}; "
        ". ./run-bounded.sh; "
        "run_bounded 60 bash -c '"
        'trap "" TERM INT HUP; '
        'printf "%s\\n" "$$" > child.pid.tmp; mv child.pid.tmp child.pid; '
        'sleep 30 & printf "%s\\n" "$!" > grand.pid.tmp; mv grand.pid.tmp grand.pid; '
        "wait'"
    )
    proc = subprocess.Popen(
        [_BASH, "-c", command],
        cwd=tmp_path,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    child_pid = ""
    grand_pid = ""
    eof_reached = False
    stdout = ""
    stderr = ""
    try:
        deadline = time.monotonic() + 10
        while not grand_pid_file.exists() and time.monotonic() < deadline:
            assert proc.poll() is None, "Shell exited before bounded child started"
            time.sleep(0.05)
        assert shell_pid_file.exists() and child_pid_file.exists() and grand_pid_file.exists()
        shell_pid = shell_pid_file.read_text(encoding="utf-8").strip()
        child_pid = child_pid_file.read_text(encoding="utf-8").strip()
        grand_pid = grand_pid_file.read_text(encoding="utf-8").strip()
        assert child_pid.isdecimal() and grand_pid.isdecimal()

        subprocess.run(
            [_BASH, "-c", 'kill -s "$1" "$2"', "_", sig, shell_pid],
            check=True,
            timeout=10,
        )
        rc = proc.wait(timeout=15)
        child_alive = subprocess.run(
            [_BASH, "-c", 'kill -0 "$1" 2>/dev/null', "_", child_pid],
            capture_output=True, text=True, timeout=10,
        ).returncode == 0
        grand_alive = subprocess.run(
            [_BASH, "-c", 'kill -0 "$1" 2>/dev/null', "_", grand_pid],
            capture_output=True, text=True, timeout=10,
        ).returncode == 0
        try:
            stdout, stderr = proc.communicate(timeout=3)
            eof_reached = True
        except subprocess.TimeoutExpired:
            eof_reached = False
    finally:
        for pid in (child_pid, grand_pid):
            if pid:
                subprocess.run(
                    [_BASH, "-c", 'kill -KILL -- "-$1" 2>/dev/null || kill -KILL "$1" 2>/dev/null || true', "_", pid],
                    capture_output=True, text=True, timeout=10,
                )
        if proc.poll() is None:
            proc.kill()
        if not eof_reached:
            stdout, stderr = proc.communicate(timeout=10)

    assert rc == expected_exit, stdout + stderr
    assert not child_alive, f"Bounded child survived SIG{sig}"
    assert not grand_alive, f"Bounded grandchild survived SIG{sig}"
    assert eof_reached, f"Pipes stayed open after SIG{sig}"
    assert f"EXIT_RC={expected_exit}" in stdout.splitlines(), stdout + stderr


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(("timed_out", "expected_rc"), [(False, 0), (False, 7), (True, 124)])
def test_run_bounded_preserves_int_and_hup_traps(tmp_path, timed_out, expected_rc):
    shutil.copyfile(_ROOT / ".pipeline" / "scripts" / "run-bounded.sh",
                    tmp_path / "run-bounded.sh")
    body = "run_bounded 1 sleep 30" if timed_out else f"run_bounded 10 bash -c 'exit {expected_rc}'"
    command = (
        "set -euo pipefail; . ./run-bounded.sh; "
        "trap 'echo prior-int' INT; trap 'echo prior-hup' HUP; "
        f"if {body}; then rc=0; else rc=$?; fi; "
        'kill -INT "$$"; kill -HUP "$$"; exit "$rc"'
    )
    result = subprocess.run(
        [_BASH, "-c", command], cwd=tmp_path, capture_output=True, text=True, timeout=20,
    )
    assert result.returncode == expected_rc, result.stdout + result.stderr
    lines = result.stdout.splitlines()
    assert "prior-int" in lines, result.stdout + result.stderr
    assert "prior-hup" in lines, result.stdout + result.stderr


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_run_bounded_clears_unset_signal_traps_on_return(tmp_path):
    shutil.copyfile(_ROOT / ".pipeline" / "scripts" / "run-bounded.sh",
                    tmp_path / "run-bounded.sh")
    command = (
        "set -euo pipefail; . ./run-bounded.sh; "
        "run_bounded 10 true; "
        'printf "TERM=%s\\nINT=%s\\nHUP=%s\\n" "$(trap -p TERM)" "$(trap -p INT)" "$(trap -p HUP)"'
    )
    result = subprocess.run(
        [_BASH, "-c", command], cwd=tmp_path, capture_output=True, text=True, timeout=20,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout.splitlines() == ["TERM=", "INT=", "HUP="]


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("finished", [False, True])
def test_background_step_stop_handles_missing_or_completed_work(tmp_path, finished):
    if finished:
        result = _background_step(tmp_path, "start", "state", "bash", "-c", "echo done")
        assert result.returncode == 0, result.stdout + result.stderr
        result = _background_step(tmp_path, "wait", "state", "20")
        assert result.returncode == 0, result.stdout + result.stderr
    result = _background_step(tmp_path, "stop", "state")
    assert result.returncode == 0, result.stdout + result.stderr
    expected = "already finished" if finished else "No background command was started"
    assert expected in result.stdout


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_background_step_stop_rejects_invalid_process_id(tmp_path):
    state = tmp_path / "state"
    state.mkdir()
    (state / "pid").write_text("0", encoding="utf-8")
    result = _background_step(tmp_path, "stop", "state")
    assert result.returncode == 1
    assert "Invalid background process ID" in result.stdout


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_background_step_rejects_late_completion_before_wait(tmp_path):
    started = _background_step(tmp_path, "start", "state", "bash", "-c", "echo finished")
    assert started.returncode == 0, started.stdout + started.stderr
    joined = _background_step(tmp_path, "wait", "state", "20")
    assert joined.returncode == 0, joined.stdout + joined.stderr
    _, finished = (tmp_path / "state" / "status").read_text(encoding="utf-8").split()
    (tmp_path / "state" / "started").write_text(str(int(finished) - 2), encoding="utf-8")
    joined = _background_step(tmp_path, "wait", "state", "1")
    assert joined.returncode == 1
    assert "did not finish within 1s of starting" in joined.stdout


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    "args",
    [(), ("start",), ("start", "state"), ("wait", "state"), ("wait", "state", "x"),
     ("join", "state", "1"), ("stop", "state", "extra")],
)
def test_background_step_rejects_bad_usage(tmp_path, args):
    result = _background_step(tmp_path, *args)
    assert result.returncode == 2
    assert "usage:" in result.stderr


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_background_step_wait_requires_a_started_command(tmp_path):
    result = _background_step(tmp_path, "wait", "missing", "5")
    assert result.returncode == 1
    assert "No background command was started in missing" in result.stdout


def test_mssql_python_macos_pr_path_builds_and_verifies_without_sql():
    stage = next(
        stage for stage in load_template("validation-stages.yml")["stages"]
        if stage["stage"] == "Build_mssql_python"
    )
    job = next(job for job in stage["jobs"] if job.get("job") == "Build_mssql_python_MacOS")
    [caller] = job["steps"]
    assert caller["template"] == "test-mssql-python-macos-template.yml"
    image = job["pool"][_ELSE]["vmImage"]
    architecture = "arm64" if image.lower().endswith("-arm64") else "x64"
    assert caller[_ELSE]["parameters"] == {"pythonArchitecture": architecture}
    steps = _macos_branch(
        load_template(caller["template"])["steps"], _PYTHON_REMOTE, False
    )
    named = {step["displayName"]: step for step in steps if "displayName" in step}
    build = named["Build ddbc_bindings and mssql-py-core"]
    install = named["Install mssql-python packages"]
    smoke = named["Verify installed mssql-python runtime"]
    python = named["Use Python 3.13 on macOS"]
    odbc = named["Install unixODBC"]
    rust = named["Ensure pinned Rust toolchain"]
    assert python["task"] == "UsePythonVersion@0"
    assert python["inputs"] == {
        "versionSpec": "3.13",
        "architecture": "${{ parameters.pythonArchitecture }}",
        "addToPath": True,
    }
    assert odbc["script"] == "bash .pipeline/scripts/ensure-macos-brew-pkg.sh unixodbc"
    assert rust["script"] == 'bash .pipeline/scripts/ensure-rust-toolchain.sh "$PWD"'
    order = [steps.index(step) for step in (python, odbc, rust, build, install, smoke)]
    assert order == sorted(order)
    assert not any(step.get("template") == "sql-setup-template.yml" for step in steps)
    assert not any(step.get("template") == "generate-sql-password-template.yml" for step in steps)
    for absent in (
        "Wait for Colima and SQL Server",
        "Run mssql-python tests",
        "Publish mssql-python macOS test results",
        "Cleanup SQL Server",
    ):
        assert absent not in named
    assert smoke.get("condition", "succeeded()") == "succeeded()"
    for step in steps:
        assert not step.get("continueOnError", False)

    setup_results = named["Publish mssql-python macOS setup results"]
    assert setup_results["condition"] == "succeededOrFailed()"
    assert setup_results["inputs"]["failTaskOnMissingResultsFile"] is True
    assert named["Cleanup"]["condition"] == "always()"


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("count", [0, 1, 2])
@pytest.mark.parametrize("remote", [False, True])
def test_odbc_wheel_installation(tmp_path, count, remote):
    steps = load_template("test-mssql-python-macos-template.yml")["steps"]
    step = next(step for step in steps if step.get("displayName") == "Install mssql-python packages")
    assert step["env"]["MSSQL_PYTHON_BIN"] == (
        "${{ iif(parameters.remoteSql, '$(ACES_PYTHON)', 'python') }}"
    )
    source = tmp_path / "rust"
    source.mkdir()
    wheels = tmp_path / "mssql-python" / "odbc-dist"
    wheels.mkdir(parents=True)
    for index in range(count):
        (wheels / f"mssql_python_odbc-{index}.whl").touch()
    stub = 'printf "%s\\t" "$@"; printf "\\n";'
    if remote:
        interpreter = tmp_path / "venv bin" / "python"
        interpreter.parent.mkdir()
        interpreter.write_text(f"#!/bin/bash\n{stub}\n", encoding="utf-8", newline="\n")
        interpreter.chmod(0o755)
        setup = 'MSSQL_PYTHON_BIN="$PWD/../venv bin/python"\npython() { return 88; }\n'
    else:
        setup = f"MSSQL_PYTHON_BIN=python\npython() {{ {stub} }}\n"
    result = subprocess.run(
        [_BASH, "-s"], cwd=source, capture_output=True, text=True,
        input=setup + step["script"].replace("$(Build.SourcesDirectory)", "$PWD"),
    )
    assert result.returncode == (0 if count == 1 else 1), result.stdout + result.stderr
    if count == 1:
        installs = [line.split("\t")[:-1] for line in result.stdout.splitlines()]
        assert len(installs) == 2
        assert installs[0][:4] == ["-m", "pip", "install", "--no-deps"]
        assert installs[0][4].endswith("mssql_python_odbc-0.whl")
        assert installs[1][:5] == ["-m", "pip", "install", "--no-deps", "-e"]
    else:
        assert f"Expected exactly one mssql-python-odbc wheel, found {count}" in result.stdout
        assert "\t" not in result.stdout


@pytest.fixture
def installed_runtime(tmp_path, monkeypatch):
    driver = tmp_path / "driver.dylib"
    driver.touch()
    provider = {"id": "msodbcsql18", "driver_path": str(driver)}
    module = SimpleNamespace(get_native_provider_info=lambda: provider)
    monkeypatch.setitem(sys.modules, "mssql_python", module)
    monkeypatch.setattr(verify_python.metadata, "requires", lambda _: [])
    return module, provider


@pytest.mark.parametrize(
    ("requirement", "installed", "error"),
    [
        ("MSSQL_PYTHON_RS==9.9", "0.2", None),
        ("mssql-python-odbc==9.9", "0.2", None),
        ("new-dependency>=2", "3", None),
        ("new-dependency>=2", None, "Missing runtime dependency"),
        ("new-dependency>=2", "1", "update setup requirements"),
        ("inactive; python_version < '2'", None, None),
        ("optional; extra == 'feature'", None, None),
        ("new-dependency[feature]", "1", "explicit setup support"),
        ("new-dependency @ https://example.invalid/package.whl", "1", "explicit setup support"),
        ("mssql-python-rs[feature]", "0.2", "explicit setup support"),
        ("mssql-python-odbc @ https://example.invalid/package.whl", "18", "explicit setup support"),
    ],
)
def test_runtime_requirements(installed_runtime, monkeypatch, requirement, installed, error):
    monkeypatch.setattr(verify_python.metadata, "requires", lambda _: [requirement])

    def version(_):
        if installed is None:
            raise verify_python.metadata.PackageNotFoundError(requirement)
        return installed

    monkeypatch.setattr(verify_python.metadata, "version", version)
    if error:
        with pytest.raises((AssertionError, pytest.fail.Exception), match=error):
            verify_python.test_installed_runtime()
    else:
        verify_python.test_installed_runtime()


@pytest.mark.parametrize("reason", [None, "PullRequest", "IndividualCI"])
@pytest.mark.parametrize(
    "case", ["ok", "bad-id", "missing-path", "nonexistent-path", "missing-api",
             "required-argument", "query-error", "import-error"],
)
def test_provider_failure_policy(installed_runtime, monkeypatch, capsys, reason, case):
    module, provider = installed_runtime
    if reason is None:
        monkeypatch.delenv("BUILD_REASON", raising=False)
    else:
        monkeypatch.setenv("BUILD_REASON", reason)
    if case == "bad-id":
        provider["id"] = "other"
    elif case == "missing-path":
        provider.pop("driver_path")
    elif case == "nonexistent-path":
        provider["driver_path"] += ".missing"
    elif case == "missing-api":
        del module.get_native_provider_info
    elif case == "required-argument":
        module.get_native_provider_info = lambda required: provider
    elif case == "query-error":
        def broken_query():
            raise TypeError("unexpected provider failure")
        module.get_native_provider_info = broken_query
    elif case == "import-error":
        monkeypatch.setitem(sys.modules, "mssql_python", None)
    if case == "ok":
        verify_python.test_installed_runtime()
    else:
        expected = {"query-error": TypeError, "import-error": ModuleNotFoundError}.get(
            case, pytest.skip.Exception if reason == "IndividualCI" else pytest.fail.Exception,
        )
        with pytest.raises(expected):
            verify_python.test_installed_runtime()
    output = capsys.readouterr().out
    assert ("mssqlPythonReady]true" in output) == (case == "ok")
    assert ("type=warning" in output) == (
        reason == "IndividualCI" and case not in ("ok", "query-error", "import-error")
    )


def test_pin_validation_is_not_path_filtered_or_optional():
    pipeline = yaml.safe_load(
        (_ROOT / ".pipeline" / "validation-pipeline.yml").read_text(encoding="utf-8")
    )
    # Server-side PR filters also need to include .pipeline/ (see scripts/README.md).
    assert "pr" not in pipeline
    stages = load_template("validation-stages.yml")["stages"]
    stage = next(stage for stage in stages if stage["stage"] == "Build_mssql_python")
    assert stage["dependsOn"] == ["InitializeValidation"]
    assert stage["condition"] == (
        "and(not(canceled()), "
        "eq(dependencies.InitializeValidation.result, 'Succeeded'), "
        "eq('${{ parameters.RunFuzz }}', 'false'), "
        "eq('${{ parameters.RunLongHaul }}', 'false'), "
        "or(ne(variables['Build.Reason'], 'PullRequest'), "
        "ne(dependencies.InitializeValidation.outputs['Initialize.SetDuplicateState.skipDuplicate'], 'true')))"
    )
    for job in stage["jobs"]:
        assert "condition" not in job
        assert "continueOnError" not in job
    build = next(stage for stage in stages if stage["stage"] == "Build")
    linux = next(job for job in build["jobs"] if job.get("job") == "Build_Linux")
    assert any(
        "unittest discover -s .pipeline/scripts" in step.get("bash", "")
        for step in linux["steps"]
    )


def test_alpine_gssapi_compilation_still_runs_on_prs():
    steps = load_template("build-template-alpine.yml")["steps"]
    build = next(
        step for step in steps
        if step.get("displayName") == "Rust Alpine container build"
    )
    assert build["condition"] == "succeeded()"
    assert "/workspace/scripts/dockerentry/alpine-build.sh" in build["script"]
    script = (_ROOT / "scripts" / "dockerentry" / "alpine-build.sh").read_text(
        encoding="utf-8"
    )
    assert "cargo nextest archive" in script
    assert "--features mssql-tds/gssapi," in script


@pytest.mark.parametrize(
    ("relative_path", "command", "expected_count"),
    [
        (".pipeline/scripts/containerized-build.sh", "cargo nextest archive", 1),
        ("scripts/dockerentry/alpine-build.sh", "cargo nextest archive", 1),
        (".pipeline/scripts/containerized-test.sh", "cargo llvm-cov nextest", 1),
        (".pipeline/scripts/containerized-test.sh", "cargo llvm-cov report", 1),
        (".pipeline/templates/build-template.yml", "cargo llvm-cov nextest", 2),
        (".pipeline/templates/build-template.yml", "cargo llvm-cov report", 2),
    ],
)
def test_rust_driver_and_mock_are_included_in_ci_archives_and_pr_tests(
    relative_path, command, expected_count
):
    source = (_ROOT / relative_path).read_text(encoding="utf-8")
    commands = [line for line in source.splitlines() if command in line]
    assert len(commands) == expected_count
    for selected in commands:
        assert "--package mssql-tds" in selected
        assert "--package mssql-mock-tds" in selected
        assert "--package mssql-rs" in selected
        if command == "cargo llvm-cov report":
            assert "--features" not in selected
        else:
            for feature in ("arrow", "jiff", "serde", "time"):
                assert f"mssql-rs/{feature}" in selected
        if command == "cargo nextest archive":
            # Archive filtersets require a newer nextest than the pipeline pins.
            assert not re.search(r"(?:^|\s)(?:-E|--filterset)(?:\s|=)", selected)


@pytest.mark.parametrize(
    "entrypoint", ["alpine.sh", "azlinux3.sh", "deb-bookworm.sh", "rhel.sh", "sles.sh"]
)
def test_archive_consumers_exclude_compile_fixtures(entrypoint):
    script = (_ROOT / "scripts" / "dockerentry" / entrypoint).read_text(encoding="utf-8")
    command = next(line for line in script.splitlines() if "cargo nextest run" in line)
    assert '--archive-file "$ARCHIVE_NAME"' in command
    assert "-E 'not (test(connectivity) | (package(mssql-rs) & binary(data_api_compile)))'" in command


def test_compile_fixtures_run_in_build_container_for_non_pr_builds():
    script = (_ROOT / ".pipeline" / "scripts" / "containerized-build.sh").read_text(
        encoding="utf-8"
    )
    match = re.search(r'if \[ "\$IS_PR_BUILD" != "true" \]; then\n(.*?)\nfi', script, re.S)
    assert match
    command = match.group(1)
    assert "cargo nextest run" in command
    assert "--package mssql-rs" in command
    assert "--test data_api_compile" in command
    for feature in ("arrow", "jiff", "serde", "time"):
        assert f"mssql-rs/{feature}" in command


def test_standalone_driver_forwards_core_default_features():
    manifest = tomllib.loads((_ROOT / "mssql-rs" / "Cargo.toml").read_text(encoding="utf-8"))
    assert manifest["dependencies"]["mssql-tds"]["default-features"] is False
    assert "mssql-tds/default" in manifest["features"]["default"]


def test_mssql_python_odbc_failures_are_advisory_only_in_ci():
    template_path = _TEMPLATES / "test-mssql-python-odbc-template.yml"
    template = template_path.read_text(encoding="utf-8")
    steps = yaml.safe_load(template)["steps"]
    test_step = next(
        step
        for step in steps
        if step.get("displayName") == "Run mssql-python tests against mssql-odbc"
    )
    assert "continueOnError" not in test_step
    assert 'exit "$rc"' in test_step["script"]
    assert "task.complete result=SucceededWithIssues" in test_step["script"]
    publish = next(step for step in steps if step.get("task") == "PublishTestResults@2")
    assert publish["inputs"]["failTaskOnFailedTests"] is False

    # A docker-exec launch failure (125/126/127), or the runner's own exit 2
    # for a broken harness, both mean the tests said nothing about the driver,
    # so each must still fail the job (exit "$rc") through a branch that says
    # so rather than reporting it as a driver test failure.
    assert re.search(r"\b2\)", test_step["script"])
    assert re.search(r"125\|126\|127\)", test_step["script"])
    assert "exit \"$rc\"" in test_step["script"].rsplit("esac", 1)[-1]

    # Harness failures must not be masked by a job-level continueOnError.
    stages = yaml.safe_load(
        (_TEMPLATES / "validation-stages.yml").read_text(encoding="utf-8")
    )["stages"]
    build_mssql_python = next(stage for stage in stages if stage["stage"] == "Build_mssql_python")
    odbc_job = next(
        job
        for job in build_mssql_python["jobs"]
        if job.get("job") == "Test_mssql_python_on_mssql_odbc"
    )
    assert "continueOnError" not in odbc_job

    # A dirty run must still exit nonzero from the runner itself, not just from
    # the step that wraps it.
    runner = (_ROOT / ".pipeline" / "scripts" / "run-mssql-python-odbc-tests.sh").read_text(
        encoding="utf-8"
    )
    dirty_run_parts = runner.split('if [ "$failed" -gt 0 ]', 1)
    assert len(dirty_run_parts) == 2, "dirty-run guard line not found in runner script"
    assert re.search(r"\bexit 1\b", dirty_run_parts[1])


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("pytest_exit", "runner_exit"),
    [(0, 0), (1, 1), (2, 1), (3, 2), (4, 2), (5, 0),
     (124, 1), (125, 2), (126, 2), (127, 2), (137, 1), (139, 1)],
)
def test_odbc_runner_distinguishes_harness_errors(tmp_path, pytest_exit, runner_exit):
    tests = tmp_path / "tests"
    tests.mkdir()
    (tests / "test_pass.py").touch()
    (tests / "test_result.py").touch()
    runner = _ROOT / ".pipeline" / "scripts" / "run-mssql-python-odbc-tests.sh"
    (tmp_path / "runner.sh").write_text(runner.read_text(encoding="utf-8"), newline="\n")
    script = f"""
    python() {{ return 0; }}
    timeout() {{
        for arg in "$@"; do
            case "$arg" in
                tests/test_pass.py) return 0 ;;
                tests/test_result.py) return {pytest_exit} ;;
            esac
        done
        echo "Unexpected timeout arguments: $*" >&2
        return 125
    }}
    MSSQL_PYTHON_DIR="$2" TEST_RESULTS_DIR="$2/test-results" \
        PYTEST_FILE_TIMEOUT=10s PYTEST_TOTAL_BUDGET=120s source "$1"
    """
    script_path = tmp_path / "run-test.sh"
    script_path.write_text(script, encoding="utf-8", newline="\n")
    result = subprocess.run(
        [_BASH, script_path.name, "./runner.sh", "."],
        cwd=tmp_path, capture_output=True, text=True,
    )
    assert result.returncode == runner_exit, result.stdout + result.stderr
    assert "Unexpected timeout arguments" not in result.stderr
    assert f"passed: {2 if pytest_exit == 0 else 1} |" in result.stdout
    assert f"harness errors: {int(runner_exit == 2)}" in result.stdout
    assert len(list((tmp_path / "test-results").glob("*.xml"))) == 2


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("env", "expected"),
    [("", None), ("PYTEST_MARK_EXPR='not slow'", "not slow"), ("PYTEST_MARK_EXPR=''", "")],
)
def test_odbc_runner_forwards_marker_expression(tmp_path, env, expected):
    (tmp_path / "tests").mkdir()
    (tmp_path / "tests" / "test_a.py").touch()
    runner = _ROOT / ".pipeline" / "scripts" / "run-mssql-python-odbc-tests.sh"
    (tmp_path / "runner.sh").write_text(runner.read_text(encoding="utf-8"), newline="\n")
    script = f"""
    python() {{ return 0; }}
    timeout() {{ printf '%s\\n' "$@" > "$PWD/args"; }}
    {env} MSSQL_PYTHON_DIR="$2" TEST_RESULTS_DIR="$2/test-results" \
        PYTEST_FILE_TIMEOUT=10s PYTEST_TOTAL_BUDGET=120s source "$1"
    """
    script_path = tmp_path / "run-test.sh"
    script_path.write_text(script, encoding="utf-8", newline="\n")
    result = subprocess.run(
        [_BASH, script_path.name, "./runner.sh", "."],
        cwd=tmp_path, capture_output=True, text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    args = (tmp_path / "args").read_text(encoding="utf-8").splitlines()
    pytest_args = args[args.index("tests/test_a.py"):]
    if expected is None:
        assert "-m" not in pytest_args
    else:
        assert pytest_args[pytest_args.index("-m") + 1] == expected


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("env", "expected"),
    [
        ("", []),
        ("PYTEST_DESELECT=''", []),
        ("PYTEST_DESELECT='tests/test_a.py::test_x'", ["tests/test_a.py::test_x"]),
        (
            "PYTEST_DESELECT='tests/test_a.py::test_x  tests/test_b.py::test_y[1]'",
            ["tests/test_a.py::test_x", "tests/test_b.py::test_y[1]"],
        ),
        (
            "PYTEST_DESELECT=$'tests/test_a.py::test_x\\n\\ttests/test_b.py::test_y\\n'",
            ["tests/test_a.py::test_x", "tests/test_b.py::test_y"],
        ),
    ],
)
def test_odbc_runner_forwards_deselected_tests(tmp_path, env, expected):
    (tmp_path / "tests").mkdir()
    (tmp_path / "tests" / "test_a.py").touch()
    runner = _ROOT / ".pipeline" / "scripts" / "run-mssql-python-odbc-tests.sh"
    (tmp_path / "runner.sh").write_text(runner.read_text(encoding="utf-8"), newline="\n")
    script = f"""
    python() {{ return 0; }}
    timeout() {{ printf '%s\\n' "$@" > "$PWD/args"; }}
    {env} MSSQL_PYTHON_DIR="$2" TEST_RESULTS_DIR="$2/test-results" \
        PYTEST_FILE_TIMEOUT=10s PYTEST_TOTAL_BUDGET=120s source "$1"
    """
    script_path = tmp_path / "run-test.sh"
    script_path.write_text(script, encoding="utf-8", newline="\n")
    result = subprocess.run(
        [_BASH, script_path.name, "./runner.sh", "."],
        cwd=tmp_path, capture_output=True, text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    args = (tmp_path / "args").read_text(encoding="utf-8").splitlines()
    pytest_args = args[args.index("tests/test_a.py"):]
    deselected = [pytest_args[i + 1] for i, arg in enumerate(pytest_args) if arg == "--deselect"]
    assert deselected == expected


def test_mssql_python_odbc_job_deselects_only_timing_flaky_tests():
    template = load_template("test-mssql-python-odbc-template.yml")
    params = {p["name"]: p["default"] for p in template["parameters"]}
    assert params["pytestDeselect"] == [
        "tests/test_021_concurrent_connection_perf.py::test_concurrent_connection_gil_release",
    ]
    step = next(
        step for step in template["steps"]
        if step.get("displayName") == "Run mssql-python tests against mssql-odbc"
    )
    assert "PYTEST_DESELECT=\"${{ join(' ', parameters.pytestDeselect) }}\"" in step["script"]


def test_mssql_python_odbc_job_includes_non_slow_stress_tests():
    template = load_template("test-mssql-python-odbc-template.yml")
    params = {p["name"]: p["default"] for p in template["parameters"]}
    assert params["pytestMarker"] == "not slow"
    step = next(
        step for step in template["steps"]
        if step.get("displayName") == "Run mssql-python tests against mssql-odbc"
    )
    assert 'PYTEST_MARK_EXPR="${{ parameters.pytestMarker }}"' in step["script"]


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("template", "display_name", "command", "remote"),
    [
        ("test-mssql-python-macos-template.yml", "Run mssql-python tests", "aces_python", True),
        (
            "test-mssql-python-odbc-template.yml",
            "Run mssql-python tests against mssql-odbc",
            "docker",
            False,
        ),
    ],
)
@pytest.mark.parametrize("exit_code", [0, 1, 2, 3, 4, 5, 125, 126, 127, 137])
@pytest.mark.parametrize("reason", ["PullRequest", "IndividualCI", "BatchedCI", "Manual", "Schedule", ""])
def test_python_pipeline_test_exit_codes(tmp_path, template, display_name, command, remote, exit_code, reason):
    steps = load_template(template)["steps"]
    if "macos" in template:
        steps = _macos_branch(steps, _PYTHON_REMOTE, remote)
    step = next(step for step in steps if step.get("displayName") == display_name)
    script = step["script"].replace("$(Build.SourcesDirectory)", "/source workspace")
    setup = ""
    probe = ""
    if "macos" in template:
        values = {
            "$(ACES_PYTHON)": "aces_python",
            "$(DB_HOST)": "192.0.2.10",
            "$(DB_PORT)": "15433",
            "$(SQL_PASSWORD)": tmp_path.name,
        }
        setup = "export DB_HOST='192.0.2.10'\n" + "".join(
            f"export {key}='{values[step['env'][key]]}'\n"
            for key in ("MSSQL_PYTHON_BIN", "REMOTE_SQL_HOST", "REMOTE_SQL_PORT", "SQL_PASSWORD")
        )
        probe = (
            'bash -c \'test "$DB_HOST" = "192.0.2.10,15433" && '
            'test "$SQL_SERVER" = "192.0.2.10,15433" && '
            'test "$DB_CONNECTION_STRING" = '
            '"Server=tcp:192.0.2.10,15433;Database=master;Uid=sa;Pwd=$SQL_PASSWORD;TrustServerCertificate=yes"\' '
            '|| return 98; '
        )
    script = re.sub(r"\$\{\{.*?\}\}", "10m", script)
    script_path = tmp_path / "run-step.sh"
    script_path.write_text(
        f"BUILD_REASON='{reason}'\nMSSQL_PYTHON_BIN=python\n"
        f"{setup}"
        "pytest() { echo 'stale pytest launcher'; return 88; }\n"
        f"{command}() {{ {probe}printf '<%s>' \"$@\"; printf '\\n'; return {exit_code}; }}\n{script}",
        encoding="utf-8", newline="\n",
    )
    result = subprocess.run(
        [_BASH, script_path.name],
        cwd=tmp_path, capture_output=True, text=True,
    )
    advisory = exit_code == 1 and reason not in ("PullRequest", "")
    assert result.returncode == (0 if advisory else exit_code), result.stderr
    if "macos" in template:
        assert (
            "<-m><pytest></source workspace/mssql-py-core/tests/mssql_python/>"
            "<-v><--tb=short><--junitxml=/source workspace/pytest-mssql-python-macos-results.xml>"
        ) in result.stdout.splitlines()
        assert "stale pytest launcher" not in result.stdout
    assert ("task.logissue type=warning" in result.stdout) == advisory
    assert ("task.complete result=SucceededWithIssues;" in result.stdout) == advisory


@pytest.mark.parametrize("architecture", ["x64", "ARM64"])
def test_linux_compilation_and_pr_tests_remain_enabled(architecture):
    steps = load_template("build-template-container.yml")["steps"]
    build = next(step for step in steps if step.get("displayName") == "Build in Container")
    assert build.get("condition", "succeeded()") == "succeeded()"
    operator = "eq" if architecture == "ARM64" else "ne"
    branch = f"${{{{ if {operator}(parameters.architecture, 'ARM64') }}}}"
    tests = next(
        step for group in steps for step in group.get(branch, [])
        if step.get("displayName") == "Run Tests and Coverage"
    )
    assert tests["condition"] == _PR
    assert "/workspace/.pipeline/scripts/containerized-test.sh" in tests["script"]


def test_miri_is_limited_to_windows_and_linux_x64_pr_jobs():
    build = next(
        stage for stage in load_template("validation-stages.yml")["stages"]
        if stage["stage"] == "Build"
    )
    toolchain = build["variables"]["miriToolchain"]
    assert re.fullmatch(r"nightly-\d{4}-\d{2}-\d{2}", toolchain)
    guide = (_ROOT / "mssql-odbc" / "docs" / "testing.md").read_text(encoding="utf-8")
    assert set(re.findall(r"nightly-\d{4}-\d{2}-\d{2}", guide)) == {toolchain}, (
        "Update mssql-odbc/docs/testing.md's Miri version when changing miriToolchain"
    )
    expected = {
        "Build_Windows": ("pwsh", "x86_64-pc-windows-msvc", "Windows x64"),
        "Build_Linux": ("bash", "x86_64-unknown-linux-gnu", "Linux x64"),
    }
    found = set()
    for job in build["jobs"]:
        runs = [
            step for step in job.get("steps", [])
            if step.get("displayName", "").startswith("Run ODBC Miri tests")
        ]
        if not runs:
            continue
        found.add(job["job"])
        shell, target, label = expected[job["job"]]
        assert len(runs) == 1
        run = runs[0]
        assert run["condition"] == _PR
        assert not run.get("continueOnError", False)
        command = run[shell]
        assert "rustup toolchain install $(miriToolchain)" in command
        assert "--component miri,rust-src" in command
        setup = f"cargo +$(miriToolchain) miri setup --target {target}"
        fetch = "cargo +$(miriToolchain) fetch"
        test = "cargo +$(miriToolchain) miri nextest run"
        assert setup in command
        assert fetch in command
        assert test in command
        assert command.index(setup) < command.index(fetch) < command.index(test)
        assert command.count("$(miriToolchain)") == 4
        assert "nightly-" not in command
        assert f"--target {target}" in command
        for argument in (
            "--frozen", "--package mssqlodbc", "--lib",
            "--profile miri-odbc", "--no-fail-fast", "--no-tests=fail",
        ):
            assert argument in command
        if shell == "pwsh":
            assert command.count("if ($LASTEXITCODE -ne 0) { throw ") == 4
            assert run["env"]["MIRIFLAGS"] == "-Zmiri-seed=0"
        else:
            assert command.count("set -euo pipefail") == 2
            assert "docker-cargo-run.sh --rm" in command
            assert "ghcr.io/microsoft/mssql-rs/build/ubuntu:22.04" in command
            assert "-e MIRIFLAGS=-Zmiri-seed=0" in command
        publish = next(
            step for step in job["steps"]
            if step.get("displayName") == f"Publish ODBC Miri test results ({label})"
        )
        assert job["steps"].index(run) < job["steps"].index(publish)
        assert publish["task"] == "PublishTestResults@2"
        assert publish["condition"] == _PR.replace("succeeded()", "succeededOrFailed()")
        assert publish["inputs"]["testResultsFormat"] == "JUnit"
        assert publish["inputs"]["testResultsFiles"] == (
            "$(Build.SourcesDirectory)/target/nextest/miri-odbc/junit.xml"
        )
        assert publish["inputs"]["failTaskOnFailedTests"] is True
        assert publish["inputs"]["failTaskOnMissingResultsFile"] is True
    assert found == expected.keys()


def test_linux_x64_frees_dead_builds_before_the_alpine_build():
    build = next(
        stage for stage in load_template("validation-stages.yml")["stages"]
        if stage["stage"] == "Build"
    )
    steps = next(job for job in build["jobs"] if job.get("job") == "Build_Linux")["steps"]
    publish = next(
        i for i, step in enumerate(steps)
        if step.get("displayName") == "Publish ODBC Miri test results (Linux x64)"
    )
    free = next(
        i for i, step in enumerate(steps)
        if step.get("displayName") == "Free disk space before the Alpine build"
    )
    alpine = next(
        i for i, step in enumerate(steps) if step.get("template") == "build-template-alpine.yml"
    )
    assert publish < free < alpine
    script = steps[free]["bash"]
    assert "set -euo pipefail" in script
    assert "target/llvm-cov-target" in script
    assert "target/miri" in script
    assert "target/nextest" not in script


def test_shared_miri_filter_does_not_require_the_odbc_package():
    config = (_ROOT / ".config" / "nextest.toml").read_text(encoding="utf-8")
    profile = config.split("[profile.miri-odbc]\n", 1)[1].split("\n[", 1)[0]
    assert (
        "default-filter = 'test(::memory_safety::) | "
        "test(conversion::param_buffer::tests::misaligned_)'"
    ) in profile


def test_macos_ci_runs_native_odbc_e2e_against_remote_sql():
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    job = next(
        job for job in _macos_branch(build["jobs"], _MACOS_REMOTE, True)
        if job.get("job") == "Test_MacOS"
    )
    assert not any(
        job.get("job") == "Test_MacOS" for job in _macos_branch(build["jobs"], _MACOS_REMOTE, False)
    )
    assert job["pool"]["name"] == "${{ parameters.macOSAcesPool }}"
    steps = job["steps"]
    rust = next(step for step in steps if step.get("template") == "build-template.yml")
    assert rust["parameters"].get("enableTests", True) is True
    assert rust["parameters"]["prebuildTests"] is True
    [connect] = rust["parameters"]["beforeTestSteps"]
    assert connect["template"] == "macos-vpn-template.yml"
    assert connect["parameters"]["phase"] == "connect"
    install = next(
        step for step in steps
        if step.get("displayName") == "Install ODBC C++ e2e dependencies (macOS)"
    )
    run = next(
        step for step in steps
        if step.get("displayName") == "Run ODBC C++ e2e tests (macOS)"
    )
    publish = next(
        step for step in steps
        if step.get("displayName") == "Publish ODBC e2e test results (macOS)"
    )
    teardown = next(
        step for step in steps
        if step.get("template") == "macos-vpn-template.yml"
        and step["parameters"]["phase"] == "teardown"
    )
    order = [steps.index(step) for step in (rust, install, run, publish, teardown)]
    assert order == sorted(order)
    assert run["env"]["ODBC_TEST_SERVER"] == "$(DB_HOST),$(DB_PORT)"


def test_non_windows_format_installs_rustfmt_first():
    steps = load_template("build-template.yml")["steps"]
    non_windows = next(
        group for group in steps
        if "${{ if ne(parameters.osType, 'Windows') }}" in group
    )
    branch = non_windows["${{ if ne(parameters.osType, 'Windows') }}"]
    install = next(step for step in branch if step.get("displayName") == "Install Rustfmt")
    fmt = next(
        step for step in branch
        if step.get("displayName") == "Check Format (workspace, mssql-py-core, mssql-mock-tds-py)"
    )
    assert branch.index(install) < branch.index(fmt)
    assert install["script"] == "rustup component add rustfmt"
    assert install["condition"] == fmt["condition"]
    assert install["retryCountOnTaskFailure"] == 3


def test_macos_pr_validation_builds_and_exercises_native_js_tooling():
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    macos = next(job for job in build["jobs"] if job.get("job") == "Build_MacOS")
    template = next(
        step for step in macos["steps"]
        if step.get("template") == "build-template.yml"
    )
    assert template["parameters"]["enableJsBuild"] is True
    group = next(
        step["${{ if eq(parameters.enableJsBuild, true) }}"]
        for step in load_template("build-template.yml")["steps"]
        if "${{ if eq(parameters.enableJsBuild, true) }}" in step
    )
    step = next(step for step in group if step.get("displayName") == "Build JS Integration")
    command = step["bash"]
    assert command.startswith("set -e\n")
    assert command.index("corepack yarn install --immutable") < command.index("corepack yarn build\n")
    test = "corepack yarn exec ava __test__/unittests/dependency_tooling.spec.mjs"
    assert command.index("corepack yarn buildapi") < command.index(test)
    assert not step.get("continueOnError", False)
    assert step.get("condition", "succeeded()") == "succeeded()"


def test_macos_builds_set_a_supported_deployment_target():
    steps = load_template("build-template.yml")["steps"]
    group = next(step for step in steps if "${{ if eq(parameters.osType, 'MacOS') }}" in step)
    setup = group["${{ if eq(parameters.osType, 'MacOS') }}"][0]
    assert setup["displayName"] == "Set macOS deployment target"
    assert "${MACOSX_DEPLOYMENT_TARGET:-10.15}" in setup["bash"]
    assert "task.setvariable variable=MACOSX_DEPLOYMENT_TARGET" in setup["bash"]
    odbc = load_template("build-odbc-macos-template.yml")["steps"]
    build = next(step for step in odbc if "cargo rustc" in step.get("script", ""))
    assert build["script"].index("export MACOSX_DEPLOYMENT_TARGET") < build["script"].index("cargo rustc")
    assert "${MACOSX_DEPLOYMENT_TARGET:-10.15}" in build["script"]
    sqlcmd = (_ROOT / ".pipeline" / "scripts" / "build-mssql-sqlcmd-native.sh").read_text()
    assert '*-apple-darwin*) export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-10.15}"' in sqlcmd
    python = load_template("test-mssql-python-macos-template.yml")["steps"]
    build = next(step for step in python if "maturin build" in step.get("script", ""))
    assert build["script"].index("export MACOSX_DEPLOYMENT_TARGET") < build["script"].index("maturin build")
    assert "${MACOSX_DEPLOYMENT_TARGET:-10.15}" in build["script"]


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("deployment_target", "expected"),
    [(None, "10.15"), ("", "10.15"), ("10.15", "10.15"), ("26.0", "26.0")],
)
def test_macos_python_build_preserves_supported_deployment_targets(deployment_target, expected):
    steps = load_template("test-mssql-python-macos-template.yml")["steps"]
    build = next(step for step in steps if "maturin build" in step.get("script", ""))
    export = next(
        line for line in build["script"].splitlines()
        if line.startswith("export MACOSX_DEPLOYMENT_TARGET=")
    )
    setup = (
        "unset MACOSX_DEPLOYMENT_TARGET"
        if deployment_target is None
        else f"export MACOSX_DEPLOYMENT_TARGET='{deployment_target}'"
    )
    result = subprocess.run(
        [_BASH, "-c", f'{setup}\n{export}\nprintf "%s" "$MACOSX_DEPLOYMENT_TARGET"'],
        cwd=_ROOT, capture_output=True, text=True,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout == expected


def test_mssqlodbc_release_lto_manifests_and_templates():
    root_manifest = tomllib.loads((_ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    assert root_manifest["profile"]["release"]["lto"] is True
    assert root_manifest["profile"]["release"]["package"]["mssqlodbc"]["codegen-units"] == 1

    odbc_manifest = tomllib.loads(
        (_ROOT / "mssql-odbc" / "Cargo.toml").read_text(encoding="utf-8")
    )
    assert odbc_manifest["lib"]["crate-type"] == ["cdylib", "rlib"]

    win_steps = load_template("build-odbc-windows-template.yml")["steps"]
    win_build = next(
        line.strip()
        for step in win_steps
        for line in step.get("pwsh", "").splitlines()
        if line.strip().startswith("cargo ")
    )
    assert shlex.split(win_build) == [
        "cargo", "rustc", "--release", "--package", "mssqlodbc", "--lib", "--crate-type", "cdylib",
    ]

    mac_steps = load_template("build-odbc-macos-template.yml")["steps"]
    mac_build = next(
        line.strip()
        for step in mac_steps
        for line in step.get("script", "").splitlines()
        if line.strip().startswith("cargo ")
    )
    assert shlex.split(mac_build) == [
        "cargo", "rustc", "--release", "--target", "$(odbcTargetTriple)",
        "--package", "mssqlodbc", "--lib", "--crate-type", "cdylib",
    ]


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("rustc_invocations", "cargo_exit", "expected_exit", "expected_stderr"),
    [
        (
            [
                ["--crate-name", "build_script_build", "mssql-odbc/build.rs"],
                ["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "opt-level=3", "-C", "lto", "-C", "codegen-units=1"],
            ],
            0,
            0,
            None,
        ),
        (
            [["--crate-name=mssqlodbc", "--crate-type=cdylib", "-C", "lto=fat"]],
            0,
            0,
            None,
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-Clto"]],
            0,
            0,
            None,
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-Clto=on"]],
            0,
            0,
            None,
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-Clto=off", "-C", "lto"]],
            0,
            0,
            None,
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto", "--cfg", 'note="real -Clto=thin value"']],
            0,
            0,
            None,
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto=off", "--cfg", 'note="real -C lto value"']],
            0,
            1,
            "effective LTO is 'off'",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "opt-level=3", "-C", "codegen-units=1"]],
            0,
            1,
            "effective LTO is 'unset'",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto=off"]],
            0,
            1,
            "effective LTO is 'off'",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto=thin"]],
            0,
            1,
            "effective LTO is 'thin'",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto", "-Clto=thin"]],
            0,
            1,
            "effective LTO is 'thin'",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto", "-C", "lto=off"]],
            0,
            1,
            "effective LTO is 'off'",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto", "--codegen", "lto=off"]],
            0,
            1,
            "effective LTO is 'off'",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto", "--codegen=lto=thin"]],
            0,
            1,
            "effective LTO is 'thin'",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "--crate-type", "staticlib", "-C", "lto"]],
            0,
            1,
            "included non-cdylib crate-type(s) (staticlib)",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "--crate-type", "rlib", "-C", "lto"]],
            0,
            1,
            "included non-cdylib crate-type(s) (rlib)",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type=cdylib,rlib", "-C", "lto"]],
            0,
            1,
            "included non-cdylib crate-type(s) (rlib)",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "staticlib", "-C", "lto"]],
            0,
            1,
            "included non-cdylib crate-type(s) (staticlib)",
        ),
        (
            [["--crate-name", "mssqlodbc", "-C", "lto"]],
            0,
            1,
            "did not emit --crate-type cdylib",
        ),
        (
            [],
            0,
            1,
            "rustc was never invoked for --crate-name mssqlodbc",
        ),
        (
            [["--crate-name", "mssqlodbc", "--crate-type", "cdylib", "-C", "lto"]],
            42,
            42,
            None,
        ),
    ],
)
def test_containerized_odbc_swap_build_enforces_cdylib_and_live_lto(
    tmp_path, rustc_invocations, cargo_exit, expected_exit, expected_stderr
):
    script = (
        _ROOT / ".pipeline" / "scripts" / "containerized-odbc-swap-build.sh"
    ).read_text(encoding="utf-8").replace("source ~/.cargo/env", ":")
    (tmp_path / "swap-build.sh").write_text(script, encoding="utf-8", newline="\n")
    (tmp_path / "mssql-odbc" / "scripts").mkdir(parents=True)
    (tmp_path / "mssql-odbc" / "scripts" / "finalize-artifact.sh").write_text(
        '#!/usr/bin/env bash\n: > "$PWD/mssqlodbc.so"\nprintf \'%s\\n\' "$PWD/mssqlodbc.so"\n',
        encoding="utf-8", newline="\n",
    )
    # Write NUL-delimited length-prefixed rustc invocations so fake cargo replays
    # exact OS argv arrays through the real RUSTC_WORKSPACE_WRAPPER script.
    raw = bytearray()
    for inv in rustc_invocations:
        raw.extend(f"{len(inv)}\0".encode("utf-8"))
        for arg in inv:
            raw.extend(arg.encode("utf-8") + b"\0")
    (tmp_path / "fake-rustc-invocations.bin").write_bytes(bytes(raw))
    (tmp_path / "bin").mkdir()
    (tmp_path / "bin" / "rustc").write_text(
        "#!/usr/bin/env bash\nexit 0\n",
        encoding="utf-8", newline="\n",
    )
    (tmp_path / "bin" / "cargo").write_text(
        "#!/usr/bin/env bash\n"
        "set -euo pipefail\n"
        'printf \'%s\\0\' "$#" "$@" >> "$CARGO_CALLS_FILE"\n'
        'if [ "$1" = "rustc" ]; then\n'
        '  exec 4< "$FAKE_RUSTC_INVOCATIONS"\n'
        "  while IFS= read -r -d '' argc <&4; do\n"
        "    args=()\n"
        "    for ((k = 0; k < argc; k++)); do\n"
        "      IFS= read -r -d '' a <&4\n"
        '      args+=("$a")\n'
        "    done\n"
        '    "$RUSTC_WORKSPACE_WRAPPER" rustc "${args[@]}"\n'
        "  done\n"
        "  exec 4<&-\n"
        '  exit "$FAKE_CARGO_EXIT"\n'
        "fi\n",
        encoding="utf-8", newline="\n",
    )
    result = subprocess.run(
        [
            _BASH, "-c",
            "unset RUSTC_WRAPPER CARGO_BUILD_RUSTC_WRAPPER "
            "RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER; "
            'export PATH="$PWD/bin:$PATH"; export ODBC_DROP_DIR="$PWD/drop"; '
            'export CARGO_CALLS_FILE="$PWD/cargo-calls.bin"; '
            'export FAKE_RUSTC_INVOCATIONS="$PWD/fake-rustc-invocations.bin"; '
            f'export FAKE_CARGO_EXIT="{cargo_exit}"; '
            "chmod +x ./bin/cargo ./bin/rustc; exec bash ./swap-build.sh",
        ],
        cwd=tmp_path, capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == expected_exit, result.stdout + result.stderr
    if expected_stderr is not None:
        assert expected_stderr in result.stderr, result.stderr
    tokens = [
        tok.decode("utf-8")
        for tok in (tmp_path / "cargo-calls.bin").read_bytes().split(b"\0")[:-1]
    ]
    calls = []
    idx = 0
    while idx < len(tokens):
        argc = int(tokens[idx])
        calls.append(tokens[idx + 1 : idx + 1 + argc])
        idx += 1 + argc
    assert calls == [
        ["clean", "--release", "-p", "mssqlodbc"],
        ["rustc", "--release", "-p", "mssqlodbc", "--lib", "--crate-type", "cdylib", "-v"],
    ]
    assert (tmp_path / "drop" / "mssqlodbc.so").exists() is (expected_exit == 0)


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    "wrapper_var",
    [
        "RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ],
)
def test_containerized_odbc_swap_build_rejects_preexisting_rustc_wrappers(tmp_path, wrapper_var):
    script = (
        _ROOT / ".pipeline" / "scripts" / "containerized-odbc-swap-build.sh"
    ).read_text(encoding="utf-8").replace("source ~/.cargo/env", ":")
    (tmp_path / "swap-build.sh").write_text(script, encoding="utf-8", newline="\n")
    (tmp_path / "bin").mkdir()
    (tmp_path / "bin" / "cargo").write_text(
        '#!/usr/bin/env bash\nprintf "%s\\n" "$1" >> "$PWD/cargo-subcmds.txt"\n',
        encoding="utf-8", newline="\n",
    )
    result = subprocess.run(
        [
            _BASH, "-c",
            "unset RUSTC_WRAPPER CARGO_BUILD_RUSTC_WRAPPER "
            "RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER; "
            f'export {wrapper_var}="/usr/bin/fake-wrapper"; '
            'export PATH="$PWD/bin:$PATH"; export ODBC_DROP_DIR="$PWD/drop"; '
            "chmod +x ./bin/cargo; exec bash ./swap-build.sh",
        ],
        cwd=tmp_path, capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 1, result.stdout + result.stderr
    assert f"pre-existing {wrapper_var}=/usr/bin/fake-wrapper" in result.stderr
    assert not (tmp_path / "cargo-subcmds.txt").exists()
    assert not (tmp_path / "drop" / "mssqlodbc.so").exists()


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    ("release", "expected_args"),
    [
        (True, ["rustc", "--release", "--lib", "--crate-type", "cdylib", "--features", "e2e-test-client-code-page"]),
        (False, ["build", "--features", "e2e-test-client-code-page"]),
    ],
)
def test_odbc_e2e_bash_scripts_use_cdylib_crate_type_for_release(tmp_path, release, expected_args):
    e2e_dir = tmp_path / "mssql-odbc" / "tests" / "e2e"
    scripts_dir = tmp_path / "mssql-odbc" / "scripts"
    e2e_dir.mkdir(parents=True)
    scripts_dir.mkdir(parents=True)
    shutil.copy2(_ROOT / "mssql-odbc" / "tests" / "e2e" / "build_e2e.sh", e2e_dir / "build_e2e.sh")
    (scripts_dir / "finalize-artifact.sh").write_text(
        '#!/usr/bin/env bash\n: > "$PWD/fake-driver.so"\nprintf \'%s\\n\' "$PWD/fake-driver.so"\n',
        encoding="utf-8", newline="\n",
    )
    (tmp_path / "bin").mkdir()
    (tmp_path / "bin" / "cargo").write_text(
        '#!/usr/bin/env bash\nprintf \'%s\\n\' "$@" > "$CARGO_ARGS_FILE"\n',
        encoding="utf-8", newline="\n",
    )
    (tmp_path / "bin" / "cmake").write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8", newline="\n")

    flag = "--release" if release else ""
    build_res = subprocess.run(
        [
            _BASH, "-c",
            f'export PATH="$PWD/bin:$PATH"; export CARGO_ARGS_FILE="$PWD/build-e2e-args.txt"; '
            f'chmod +x ./bin/cargo ./bin/cmake; exec bash ./mssql-odbc/tests/e2e/build_e2e.sh {flag}',
        ],
        cwd=tmp_path, capture_output=True, text=True, timeout=30,
    )
    assert build_res.returncode == 0, build_res.stdout + build_res.stderr
    assert (tmp_path / "build-e2e-args.txt").read_text(encoding="utf-8").splitlines() == expected_args

    run_e2e = (_ROOT / "mssql-odbc" / "tests" / "e2e" / "run_e2e.sh").read_text(encoding="utf-8")
    start = run_e2e.index("build_rust_driver() {")
    end = run_e2e.index("\n}\n", start) + 3
    build_fn = run_e2e[start:end]
    build_type = "release" if release else "debug"
    (tmp_path / "run-e2e-driver.sh").write_text(
        f"""set -euo pipefail
ODBC_CRATE_DIR="$PWD/mssql-odbc"
BUILD_DIR="$PWD/mssql-odbc/tests/e2e/build"
BUILD_TYPE="{build_type}"
SKIP_BUILD=0
DRIVER_OVERRIDE=""
COVERAGE=0
{build_fn}
build_rust_driver
""",
        encoding="utf-8", newline="\n",
    )
    run_res = subprocess.run(
        [
            _BASH, "-c",
            'export PATH="$PWD/bin:$PATH"; export CARGO_ARGS_FILE="$PWD/run-e2e-args.txt"; '
            "exec bash ./run-e2e-driver.sh",
        ],
        cwd=tmp_path, capture_output=True, text=True, timeout=30,
    )
    assert run_res.returncode == 0, run_res.stdout + run_res.stderr
    assert (tmp_path / "run-e2e-args.txt").read_text(encoding="utf-8").splitlines() == expected_args


@pytest.mark.skipif(shutil.which("pwsh") is None, reason="needs pwsh")
@pytest.mark.parametrize(
    ("release", "expected_args"),
    [
        (True, ["rustc", "--release", "--lib", "--crate-type", "cdylib", "--features", "e2e-test-client-code-page"]),
        (False, ["build", "--features", "e2e-test-client-code-page"]),
    ],
)
def test_windows_e2e_runner_uses_cdylib_crate_type_for_release(tmp_path, release, expected_args):
    source = _WINDOWS_E2E.read_text(encoding="utf-8")
    anchor = source.index('Write-Host "=== Building mssql-odbc ($BuildType) ==="')
    start = source.index("if ($Release) {", anchor)
    end = source.index("} finally {", start)
    block = source[start:end]
    args_file = tmp_path / "cargo-args.txt"
    command = f"""
$ErrorActionPreference = 'Stop'
$Release = {'$true' if release else '$false'}
function Invoke-Checked([string]$Label, [scriptblock]$Body) {{ & $Body }}
function cargo {{ $args | Set-Content -LiteralPath '{args_file}' -Encoding utf8 }}
{block}
"""
    result = subprocess.run(
        ["pwsh", "-NoProfile", "-NonInteractive", "-Command", command],
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert args_file.read_text(encoding="utf-8").splitlines() == expected_args


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_run_e2e_skip_build_hint_includes_e2e_feature_and_release_lto(tmp_path):
    scripts_dir = tmp_path / "mssql-odbc" / "scripts"
    scripts_dir.mkdir(parents=True)
    (scripts_dir / "finalize-artifact.sh").write_text(
        "#!/usr/bin/env bash\nexit 1\n",
        encoding="utf-8", newline="\n",
    )
    run_e2e = (_ROOT / "mssql-odbc" / "tests" / "e2e" / "run_e2e.sh").read_text(encoding="utf-8")
    start = run_e2e.index("build_rust_driver() {")
    end = run_e2e.index("\n}\n", start) + 3
    build_fn = run_e2e[start:end]
    (tmp_path / "skip-build-hint.sh").write_text(
        f"""set -euo pipefail
ODBC_CRATE_DIR="$PWD/mssql-odbc"
BUILD_DIR="$PWD/mssql-odbc/tests/e2e/build"
BUILD_TYPE="release"
SKIP_BUILD=1
DRIVER_OVERRIDE=""
COVERAGE=0
{build_fn}
build_rust_driver
""",
        encoding="utf-8", newline="\n",
    )
    result = subprocess.run(
        [_BASH, "./skip-build-hint.sh"],
        cwd=tmp_path, capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 1, result.stdout + result.stderr
    assert "mssql-odbc/tests/e2e/build_e2e.sh [--release]" in result.stderr
    assert "cargo build -p mssqlodbc --features e2e-test-client-code-page" in result.stderr
    assert (
        "cargo rustc -p mssqlodbc --release --lib --crate-type cdylib "
        "--features e2e-test-client-code-page"
    ) in result.stderr


_ODBC_LTO_SCAN_DIRS = (".pipeline", "scripts", "mssql-odbc", "mssql-odbc-bench")
_ODBC_LTO_SCAN_EXTS = frozenset({".yml", ".yaml", ".sh", ".ps1"})
_ODBC_LTO_SKIP_PARTS = frozenset({".git", "build", "target", "_deps"})
# Sole unpublished workspace compile smoke check that invokes `cargo build
# --frozen --release` alongside `finalize-artifact.sh release` without shipping
# `mssqlodbc.so` (exact single occurrence only).
_ODBC_LTO_WORKSPACE_ALLOWLIST = {
    ".pipeline/scripts/containerized-build.sh": ("cargo", "build", "--frozen", "--release"),
}
_ODBC_CONTEXT_RE = re.compile(
    r"(?:mssql-odbc|mssqlodbc|ODBC_CRATE_DIR|OdbcCrateDir|finalize-artifact\.(?:sh|ps1))",
    re.IGNORECASE,
)
_ODBC_MANIFEST_RE = re.compile(r"(?:^|[/\\])mssql-odbc[/\\]Cargo\.toml$", re.IGNORECASE)
_CARGO_TOKEN_RE = re.compile(
    r"(?:"
    r"'(?:[^'\r\n]*[/\\])?cargo(?:\.exe)?'"
    r'|"(?:[^"\r\n]*[/\\])?cargo(?:\.exe)?"'
    r"|(?<![A-Za-z0-9_.-])(?:[A-Za-z]:)?(?:[A-Za-z0-9_.~${}/\\-]*[/\\])?cargo(?:\.exe)?"
    r")(?=\s)",
    re.IGNORECASE,
)
_CARGO_GLOBAL_VALUE_FLAGS = frozenset({"--color", "--config", "-Z", "-C"})
_FULL_LTO_VALUES = frozenset({"fat", "yes", "true", "y", "on"})
# Matches `-C lto=...`, `-Clto=...`, `--codegen lto=...`, `--codegen=lto=...`,
# `build.rustflags=["-C","lto=..."]`, `profile.release.lto=...`, etc., while
# ignoring shell glob/parameter-expansion syntax like `lto=*)` and `${cval#lto=}`
# and variable names like `effective_lto=...`.
_ANSI_C_SEP_RE = re.compile(
    r"\x1f|\\(?:U[0-9a-fA-F]{8}|u[0-9a-fA-F]{4}|x[0-9a-fA-F]{2}|[0-7]{1,3}|\^.|c.)"
)
_LTO_VALUE_RE = re.compile(
    r"(?<![A-Za-z0-9_#])(?:-C\s*|--codegen(?:=|\s+))?lto\s*=\s*"
    r"(?:(?:\"\"|'')|\\?[\"']?([A-Za-z0-9_$-]+))",
    re.IGNORECASE,
)
_PROFILE_LTO_MENTION_RE = re.compile(
    r"\b(?:CARGO_PROFILE_RELEASE_(?:PACKAGE_[A-Z0-9_]+_)?LTO|profile\.release(?:\.package\.[A-Za-z0-9_-]+)?\.lto)\b",
    re.IGNORECASE,
)
_PROFILE_LTO_FULL_ASSIGN_RE = re.compile(
    r"^(?:\s*=\s*\\?['\"]?(?:fat|yes|true|y|on)\\?['\"]?(?=$|[\s;'\",&|)}\]`])"
    r"|(?:;[^\]\r\n]*)?\](?:fat|yes|true|y|on)(?=$|['\";&|)}\]`\r\n]|\s*(?:&&|\|\||[;|&]|$)))",
    re.IGNORECASE,
)
_YAML_SCRIPT_KEYS = ("script", "bash", "pwsh", "powershell", "inlineScript", "Inline")
_PUBLISH_TASK_PREFIXES = (
    "PublishPipelineArtifact@",
    "PublishBuildArtifacts@",
    "CopyFiles@",
    "ArchiveFiles@",
    "UniversalPackages@",
)
_PUBLISH_PATH_INPUTS = (
    "targetPath",
    "path",
    "PathtoPublish",
    "SourceFolder",
    "rootFolderOrFile",
    "publishDirectory",
)
_RELEASE_DRIVER_BASENAMES = (
    "mssqlodbc.so",
    "libmssqlodbc.so",
    "mssqlodbc.dll",
    "mssqlodbc.dylib",
    "libmssqlodbc.dylib",
)
_COMMON_TARGET_TRIPLES = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
)
_NON_TRIPLE_TARGET_SUBDIRS = frozenset(
    {
        "debug",
        "doc",
        "nextest",
        "package",
        "tmp",
        "criterion",
        "llvm-cov-target",
        "miri",
        "wheels",
    }
)
_TARGET_RELEASE_DIR_RE = re.compile(r"^target/(?:[^/]+/)?release(?:/|$)", re.IGNORECASE)
_TARGET_TRIPLE_DIR_RE = re.compile(r"^target/[^/]+$", re.IGNORECASE)
_CD_DIR_RE = re.compile(
    r"(?:^|[;&|]\s*)(?:cd|pushd|Set-Location|sl)\s+(?:-Path\s+)?(?:\"([^\"]+)\"|'([^']+)'|([^\s;&|]+))",
    re.IGNORECASE,
)
_STAGE_COPY_CMD_RE = re.compile(
    r"^(?:cp|mv|install|tar|zip|rsync|copy-item|move-item)$", re.IGNORECASE
)


def _is_target_triple_dir(low: str) -> bool:
    """True when `low` is `target/<triple>` (excluding Cargo non-triple subdirs and files)."""
    if not _TARGET_TRIPLE_DIR_RE.fullmatch(low):
        return False
    subdir = low.split("/", 1)[1]
    if subdir in _NON_TRIPLE_TARGET_SUBDIRS or "." in subdir:
        return False
    return "-" in subdir or "$" in subdir


def _strip_unquoted_comment(line: str, *, is_ps1: bool) -> str:
    """Strip a trailing `# ...` comment only when unquoted and unescaped."""
    esc = "`" if is_ps1 else "\\"
    in_single = False
    in_double = False
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if in_single:
            if ch == "'":
                if is_ps1 and i + 1 < n and line[i + 1] == "'":
                    i += 2
                    continue
                in_single = False
            i += 1
            continue
        if in_double:
            if ch == esc and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_double = False
            i += 1
            continue
        if ch == esc and i + 1 < n:
            i += 2
            continue
        if ch == "'":
            in_single = True
            i += 1
            continue
        if ch == '"':
            in_double = True
            i += 1
            continue
        if ch == "#" and (i == 0 or line[i - 1].isspace()):
            return line[:i]
        i += 1
    return line


def _collapse_continuations(text: str, *, is_ps1: bool) -> list[tuple[int, str]]:
    """Collapse shell (`\\`) or PowerShell (`` ` ``) line continuations, dropping comments."""
    continuation = "`" if is_ps1 else "\\"
    logical: list[tuple[int, str]] = []
    buf = ""
    start_no = 1
    for line_no, raw in enumerate(text.splitlines(), start=1):
        stripped = raw.lstrip(" \t")
        if not buf:
            if not stripped or stripped.startswith("#"):
                continue
            start_no = line_no
        elif stripped.startswith("#"):
            continue
        body = _strip_unquoted_comment(raw, is_ps1=is_ps1).rstrip(" \t")
        if body.endswith(continuation):
            buf = f"{buf} {body[:-1].rstrip()}".strip()
        else:
            joined = f"{buf} {body}".strip() if buf else body.strip()
            if joined:
                logical.append((start_no, joined))
            buf = ""
    if buf:
        logical.append((start_no, buf))
    return logical


def _task_uses_powershell(node: dict[object, object], inherited_is_ps1: bool) -> bool:
    """Resolve whether an Azure Pipelines task step executes PowerShell."""
    task = node.get("task")
    if not isinstance(task, str):
        return inherited_is_ps1
    task_low = task.lower()
    if task_low.startswith(("powershell@", "azurepowershell@")):
        return True
    if task_low.startswith("azurecli@"):
        inputs = node.get("inputs")
        if isinstance(inputs, dict):
            stype = str(inputs.get("scriptType", "")).lower()
            if stype in ("ps", "pscore"):
                return True
        return False
    if task_low.startswith(("bash@", "cmdline@", "shellscript@", "batchscript@")):
        return False
    return inherited_is_ps1


def _collect_yaml_env_pairs(
    node: object, out: list[tuple[str, str]], pending_name: str | None = None
) -> None:
    """Recursively collect `(key, value)` pairs from Azure `env:`/`variables:` including `${{ if }}` arms."""
    if isinstance(node, list):
        for item in node:
            _collect_yaml_env_pairs(item, out, pending_name)
    elif isinstance(node, dict):
        item_name = node.get("name")
        active_name = item_name if isinstance(item_name, str) else pending_name
        if active_name is not None and "value" in node:
            val = node["value"]
            out.append((active_name, "" if val is None else str(val)))
        for k, v in node.items():
            if not isinstance(k, str):
                continue
            if active_name is not None and k in ("name", "value", "readonly"):
                continue
            if k.strip().startswith("${{") or isinstance(v, (dict, list)):
                _collect_yaml_env_pairs(v, out, active_name)
            else:
                out.append((k, "" if v is None else str(v)))


_WHOLE_SCRIPT_EXPR_RE = re.compile(r"^\s*\$\{\{.*\}\}\s*$", re.S)


def _collect_nested_strings(node: object, out: list[str]) -> None:
    """Recursively collect string literals from a template call-site `parameters:` mapping."""
    if isinstance(node, str):
        out.append(node)
    elif isinstance(node, list):
        for item in node:
            _collect_nested_strings(item, out)
    elif isinstance(node, dict):
        for val in node.values():
            _collect_nested_strings(val, out)


def _extract_yaml_script_blocks(
    node: object,
    inherited_wd: str = "",
    inherited_is_ps1: bool = False,
) -> list[tuple[str, str, bool, bool, list[tuple[str, str]]]]:
    """Extract `(label, script_text, is_ps1, in_odbc_wd, env_pairs)` from Azure YAML."""
    blocks: list[tuple[str, str, bool, bool, list[tuple[str, str]]]] = []
    if isinstance(node, list):
        for item in node:
            blocks.extend(_extract_yaml_script_blocks(item, inherited_wd, inherited_is_ps1))
    elif isinstance(node, dict):
        wd = node.get("workingDirectory", inherited_wd)
        wd_str = wd if isinstance(wd, str) else inherited_wd
        in_odbc_wd = bool(_ODBC_CONTEXT_RE.search(wd_str))
        node_is_ps1 = _task_uses_powershell(node, inherited_is_ps1)
        local_env: list[tuple[str, str]] = []
        for env_key in ("variables", "env"):
            if env_key in node:
                _collect_yaml_env_pairs(node[env_key], local_env)
        if local_env:
            # Emit an env-only block so variable-only templates and delegating callers
            # without inline script steps are still audited for degraded LTO settings.
            blocks.append(("yaml.env", "", False, in_odbc_wd, local_env))
        # Inspect top-level `parameters:` default strings and template call-site
        # `parameters:` string values so caller-supplied build commands cannot
        # bypass the audit across files.
        if isinstance(node.get("parameters"), list):
            for item in node["parameters"]:
                if isinstance(item, dict) and isinstance(item.get("default"), str):
                    default = item["default"]
                    blocks.append(("parameters.default", default, "`\n" in default, in_odbc_wd, []))
        if "template" in node and isinstance(node.get("parameters"), dict):
            callsite_strings: list[str] = []
            _collect_nested_strings(node["parameters"], callsite_strings)
            for s in callsite_strings:
                blocks.append(("template.parameters", s, "`\n" in s, in_odbc_wd, []))
        for key in _YAML_SCRIPT_KEYS:
            val = node.get(key)
            if isinstance(val, str):
                # Keep template expressions raw so safe local defaults never mask caller overrides.
                key_is_ps1 = key in ("pwsh", "powershell", "Inline") or node_is_ps1
                blocks.append((key, val, key_is_ps1, in_odbc_wd, []))
        for key, val in node.items():
            if key not in _YAML_SCRIPT_KEYS and isinstance(val, (dict, list)):
                blocks.extend(_extract_yaml_script_blocks(val, wd_str, node_is_ps1))
    return blocks


def _find_degraded_lto_in_text(text: str) -> list[str]:
    """Dialect-agnostic fail-closed check for any degraded LTO flag, env var, or Cargo config."""
    normalized = _ANSI_C_SEP_RE.sub(" ", text)
    reasons: list[str] = []
    for m in _LTO_VALUE_RE.finditer(normalized):
        val = m.group(1)
        if val is None or val.lower() not in _FULL_LTO_VALUES:
            reasons.append(f"degraded LTO flag ({m.group(0).strip()!r})")
    for m in _PROFILE_LTO_MENTION_RE.finditer(normalized):
        if not _PROFILE_LTO_FULL_ASSIGN_RE.match(normalized[m.end() :]):
            snippet = normalized[m.start() : m.end() + 24].splitlines()[0].strip()
            reasons.append(f"non-full profile LTO setting ({snippet!r})")
    return reasons


def _find_degraded_lto_in_yaml_env(env_pairs: list[tuple[str, str]]) -> list[str]:
    """Fail-closed check over all collected YAML `env:`/`variables:` pairs (all `${{ if }}` arms)."""
    reasons: list[str] = []
    for key, val in env_pairs:
        k_low = key.lower()
        if k_low.startswith("cargo_profile_release_") and k_low.endswith("_lto"):
            if val.strip().strip("\"'").lower() not in _FULL_LTO_VALUES:
                reasons.append(f"YAML env {key}={val!r}")
        elif "rustflags" in k_low:
            for reason in _find_degraded_lto_in_text(val):
                reasons.append(f"YAML env {key}: {reason}")
    return reasons


def _advance_frame_stack(line: str, start: int, end: int, stack: list[str], *, is_ps1: bool) -> None:
    """Advance enclosing quote / command-substitution frames across `line[start:end]`."""
    esc = "`" if is_ps1 else "\\"
    i = start
    while i < end:
        ch = line[i]
        top = stack[-1] if stack else None
        if top == "'":
            if is_ps1 and i + 1 < end and line[i : i + 2] == "''":
                i += 2
                continue
            if ch == "'":
                stack.pop()
            i += 1
            continue
        if top == '"':
            if ch == esc and i + 1 < end:
                i += 2
                continue
            if i + 1 < end and line[i : i + 2] == "$(":
                stack.append("$(")
                i += 2
                continue
            if ch == '"':
                stack.pop()
            i += 1
            continue
        if ch == esc and i + 1 < end:
            i += 2
            continue
        if ch in ("'", '"'):
            stack.append(ch)
            i += 1
            continue
        if i + 1 < end and line[i : i + 2] == "$(":
            stack.append("$(")
            i += 2
            continue
        if not is_ps1 and ch == "`":
            if top == "`":
                stack.pop()
            else:
                stack.append("`")
            i += 1
            continue
        if ch == ")" and top == "$(":
            stack.pop()
        i += 1


def _read_cargo_tokens(
    line: str, start: int, stop_quotes: frozenset[str], *, is_ps1: bool
) -> list[str]:
    """Read and tokenize one `cargo ...` invocation starting at `start` up to its command boundary."""
    esc = "`" if is_ps1 else "\\"
    tokens: list[str] = []
    buf: list[str] = []
    in_single = False
    in_double = False
    in_escaped_double = False
    macro_depth = 0
    i = start
    n = len(line)
    while i < n:
        ch = line[i]
        if in_escaped_double:
            if ch == esc and i + 1 < n and line[i + 1] == '"':
                in_escaped_double = False
                i += 2
                continue
            if ch == esc and i + 1 < n:
                buf.append(line[i + 1])
                i += 2
                continue
            if ch in stop_quotes:
                break
            buf.append(ch)
            i += 1
            continue
        if in_single:
            if ch == "'":
                if is_ps1 and i + 1 < n and line[i + 1] == "'":
                    buf.append("'")
                    i += 2
                    continue
                in_single = False
            else:
                buf.append(ch)
            i += 1
            continue
        if in_double:
            if ch == esc and i + 1 < n:
                buf.append(line[i + 1])
                i += 2
                continue
            if ch == '"':
                in_double = False
            else:
                buf.append(ch)
            i += 1
            continue
        if macro_depth == 0:
            if ch in stop_quotes:
                break
            if line[i : i + 2] in ("&&", "||"):
                break
            if ch in ";|(){}":
                break
            if not is_ps1 and ch == "`":
                break
            if ch == "&":
                prev_ch = line[i - 1] if i > 0 else ""
                next_ch = line[i + 1] if i + 1 < n else ""
                if prev_ch not in (">", "<") and next_ch != ">":
                    break
        if line[i : i + 3] == "${{":
            macro_depth += 2
            buf.append("${{")
            i += 3
            continue
        if ch == "$" and i + 1 < n and line[i + 1] in "({":
            macro_depth += 1
            buf.append(line[i : i + 2])
            i += 2
            continue
        if macro_depth > 0 and ch in ")}":
            macro_depth -= 1
            buf.append(ch)
            i += 1
            continue
        if macro_depth > 0:
            buf.append(ch)
            i += 1
            continue
        if '"' in stop_quotes and ch == esc and i + 1 < n and line[i + 1] == '"':
            in_escaped_double = True
            i += 2
            continue
        if ch == "'":
            in_single = True
            i += 1
            continue
        if ch == '"':
            in_double = True
            i += 1
            continue
        if ch == esc and i + 1 < n:
            buf.append(line[i + 1])
            i += 2
            continue
        if ch.isspace():
            if buf:
                tokens.append("".join(buf))
                buf = []
            i += 1
            continue
        buf.append(ch)
        i += 1
    if buf:
        tokens.append("".join(buf))
    return tokens


def _extract_cargo_commands(
    lines: list[tuple[int, str]], *, is_ps1: bool
) -> list[tuple[int, list[str]]]:
    """Universally find every `cargo` command across unquoted code, `$(...)`, backticks, and `-c` strings."""
    commands: list[tuple[int, list[str]]] = []
    stack: list[str] = []
    for line_no, line in lines:
        cursor = 0
        for match in _CARGO_TOKEN_RE.finditer(line):
            start = match.start()
            _advance_frame_stack(line, cursor, start, stack, is_ps1=is_ps1)
            cursor = start
            top = stack[-1] if stack else None
            if top == "'":
                stop_quotes = frozenset({"'"})
            elif top == '"':
                stop_quotes = frozenset({"'", '"'}) if start > 0 and line[start - 1] == "'" else frozenset({'"'})
            else:
                stop_quotes = frozenset()
            tokens = _read_cargo_tokens(line, start, stop_quotes, is_ps1=is_ps1)
            if tokens:
                commands.append((line_no, tokens))
        _advance_frame_stack(line, cursor, len(line), stack, is_ps1=is_ps1)
    return commands


def _pkg_spec_name(spec: str) -> str:
    """Extract the crate name from a Cargo package spec (`name`, `name@ver`, `url#name@ver`)."""
    base = spec.rsplit("#", 1)[-1]
    return re.split(r"[@:]", base, maxsplit=1)[0]


def _is_unresolved_selector(tok: str) -> bool:
    """True when a `-p`/`--exclude`/`--manifest-path` token still contains shell quotes or `$`."""
    return any(ch in tok for ch in ("$", '"', "'"))


def _pkg_spec_matches_mssqlodbc(spec: str) -> bool:
    """True when a Cargo `-p` package spec (literal, `@ver`, glob, or unresolved) can select `mssqlodbc`."""
    name = _pkg_spec_name(spec)
    if not name or _is_unresolved_selector(name):
        return True
    return name == "mssqlodbc" or fnmatch.fnmatchcase("mssqlodbc", name)


def _exclude_spec_excludes_mssqlodbc(spec: str) -> bool:
    """True only when a Cargo `--exclude` spec unambiguously excludes `mssqlodbc` (no `@ver` or `$`)."""
    if not spec or "@" in spec or ":" in spec or "#" in spec or _is_unresolved_selector(spec):
        return False
    return spec == "mssqlodbc" or fnmatch.fnmatchcase("mssqlodbc", spec)


def _is_workspace_root_manifest(manifest: str) -> bool:
    """True for root workspace `Cargo.toml` paths (not a sibling crate like `mssql-tds-cli/Cargo.toml`)."""
    norm = manifest.strip().replace("\\", "/")
    if norm in ("Cargo.toml", "./Cargo.toml"):
        return True
    if not norm.endswith("/Cargo.toml"):
        return False
    parent = norm[: -len("/Cargo.toml")].rstrip("/")
    base = parent.rsplit("/", 1)[-1]
    return base in ("", ".", "workspace") or base.startswith("$")


def _parse_cargo_invocation(tokens: list[str]) -> dict[str, object] | None:
    """Parse tokenized `cargo [global flags] (build|b|rustc) ...` arguments."""
    if not tokens or re.split(r"[/\\]", tokens[0])[-1].lower() not in ("cargo", "cargo.exe"):
        return None
    idx = 1
    saw_pre_subcmd_expr = False
    config_args: list[str] = []
    while idx < len(tokens):
        tok = tokens[idx]
        if tok.startswith("+"):
            idx += 1
        elif tok.startswith("${{"):
            saw_pre_subcmd_expr = True
            idx += 1
        elif tok == "--config" and idx + 1 < len(tokens):
            config_args.append(tokens[idx + 1])
            idx += 2
        elif tok.startswith("--config="):
            config_args.append(tok[9:])
            idx += 1
        elif tok in _CARGO_GLOBAL_VALUE_FLAGS:
            idx += 2
        elif any(tok.startswith(f"{flag}=") for flag in _CARGO_GLOBAL_VALUE_FLAGS) or tok.startswith("-"):
            idx += 1
        else:
            break
    if idx < len(tokens) and tokens[idx] in ("build", "b", "rustc"):
        subcmd = tokens[idx]
        idx += 1
    elif saw_pre_subcmd_expr:
        # Parameterized pre-subcommand/subcommand expression: parse all args from token 1
        # so `_has_disallowed_cargo_template_expr` can evaluate ODBC applicability.
        subcmd = "<expr>"
        idx = 1
    else:
        return None
    is_release = False
    is_workspace = False
    packages: list[str] = []
    excluded_packages: list[str] = []
    manifests: list[str] = []
    targets: list[str] = []
    has_lib = False
    cargo_crate_types: list[str] = []
    rustc_crate_types: list[str] = []
    after_double_dash = False
    while idx < len(tokens):
        tok = tokens[idx]
        if tok == "--":
            after_double_dash = True
            idx += 1
            continue
        if not after_double_dash:
            if tok == "--config" and idx + 1 < len(tokens):
                config_args.append(tokens[idx + 1])
                idx += 1
            elif tok.startswith("--config="):
                config_args.append(tok[9:])
            elif tok == "--target" and idx + 1 < len(tokens):
                targets.append(tokens[idx + 1])
                idx += 1
            elif tok.startswith("--target="):
                targets.append(tok[9:])
            elif tok in ("-r", "--release", "--profile=release"):
                is_release = True
            elif tok == "--profile" and idx + 1 < len(tokens):
                pval = tokens[idx + 1]
                if pval == "release" or _is_unresolved_selector(pval):
                    is_release = True
                idx += 1
            elif tok.startswith("--profile="):
                pval = tok[10:]
                if pval == "release" or _is_unresolved_selector(pval):
                    is_release = True
            elif tok in ("--workspace", "--all"):
                is_workspace = True
            elif tok == "--exclude" and idx + 1 < len(tokens):
                excluded_packages.append(tokens[idx + 1])
                idx += 1
            elif tok.startswith("--exclude="):
                excluded_packages.append(tok[10:])
            elif tok in ("-p", "--package") and idx + 1 < len(tokens):
                packages.append(tokens[idx + 1])
                idx += 1
            elif tok.startswith("-p") and len(tok) > 2:
                packages.append(tok[3:] if tok[2] == "=" else tok[2:])
            elif tok.startswith("--package="):
                packages.append(tok[10:])
            elif tok == "--manifest-path" and idx + 1 < len(tokens):
                manifests.append(tokens[idx + 1])
                idx += 1
            elif tok.startswith("--manifest-path="):
                manifests.append(tok[16:])
            elif tok == "--lib":
                has_lib = True
            elif tok == "--crate-type" and idx + 1 < len(tokens):
                cargo_crate_types.extend(c for c in tokens[idx + 1].split(",") if c)
                idx += 1
            elif tok.startswith("--crate-type="):
                cargo_crate_types.extend(c for c in tok[13:].split(",") if c)
        else:
            if tok == "--crate-type" and idx + 1 < len(tokens):
                rustc_crate_types.extend(c for c in tokens[idx + 1].split(",") if c)
                idx += 1
            elif tok.startswith("--crate-type="):
                rustc_crate_types.extend(c for c in tok[13:].split(",") if c)
        idx += 1

    return {
        "subcmd": subcmd,
        "tokens": tuple(tokens),
        "is_release": is_release,
        "is_workspace": is_workspace,
        "packages": packages,
        "excluded_packages": excluded_packages,
        "manifests": manifests,
        "targets": targets,
        "has_lib": has_lib,
        "cargo_crate_types": cargo_crate_types,
        "rustc_crate_types": rustc_crate_types,
        "config_args": config_args,
    }


def _audit_cargo_config_toml_path(resolved: Path, cfg_label: str) -> list[str]:
    """Audit one Cargo config TOML file for degraded release LTO settings."""
    try:
        data = tomllib.loads(resolved.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as err:
        return [f"Cargo config {cfg_label!r} could not be parsed as TOML ({err})"]

    reasons: list[str] = []

    def _check_lto_val(val: object, key: str) -> None:
        if not (val is True or (isinstance(val, str) and val.lower() == "fat")):
            reasons.append(f"Cargo config {cfg_label!r} sets {key}={val!r} instead of full LTO")

    def _check_rustflags(val: object, key: str) -> None:
        if isinstance(val, list):
            text = " ".join(str(x) for x in val)
        elif isinstance(val, str):
            text = val
        else:
            return
        for reason in _find_degraded_lto_in_text(text):
            reasons.append(f"Cargo config {cfg_label!r} ({key}): {reason}")

    profile = data.get("profile")
    if isinstance(profile, dict):
        rel = profile.get("release")
        if isinstance(rel, dict):
            if "lto" in rel:
                _check_lto_val(rel["lto"], "profile.release.lto")
            pkgs = rel.get("package")
            if isinstance(pkgs, dict):
                for pkg_name, pkg_cfg in pkgs.items():
                    if (
                        isinstance(pkg_cfg, dict)
                        and "lto" in pkg_cfg
                        and (pkg_name == "mssqlodbc" or fnmatch.fnmatchcase("mssqlodbc", pkg_name))
                    ):
                        _check_lto_val(
                            pkg_cfg["lto"], f"profile.release.package.{pkg_name}.lto"
                        )
    build_tbl = data.get("build")
    if isinstance(build_tbl, dict) and "rustflags" in build_tbl:
        _check_rustflags(build_tbl["rustflags"], "build.rustflags")
    target_tbl = data.get("target")
    if isinstance(target_tbl, dict):
        for tgt, tgt_cfg in target_tbl.items():
            if isinstance(tgt_cfg, dict) and "rustflags" in tgt_cfg:
                _check_rustflags(tgt_cfg["rustflags"], f"target.{tgt}.rustflags")
    env_tbl = data.get("env")
    if isinstance(env_tbl, dict):
        env_pairs = [
            (k, v["value"] if isinstance(v, dict) and "value" in v else v)
            for k, v in env_tbl.items()
        ]
        for reason in _find_degraded_lto_in_yaml_env(env_pairs):
            reasons.append(f"Cargo config {cfg_label!r} (env): {reason}")
    return reasons


def _audit_cargo_config_file(
    raw_arg: str,
    script_path: Path,
    repo_root: Path,
    *,
    in_odbc_wd: bool,
    extra_dirs: tuple[str, ...] = (),
) -> list[str]:
    """Audit all matching file-based `cargo --config <path>` TOML files for degraded release LTO."""
    unwrapped = raw_arg.strip()
    if len(unwrapped) >= 2 and unwrapped[0] == unwrapped[-1] and unwrapped[0] in ("'", '"') and "$" not in unwrapped:
        unwrapped = unwrapped[1:-1]
    if "=" in unwrapped:
        # Inline KEY=VALUE override; already inspected by `_find_degraded_lto_in_text`.
        return []
    if not unwrapped or re.search(r'[$"\'`]|\$\{\{', unwrapped):
        return [f"unresolved --config path ({raw_arg!r}) cannot be verified for full LTO"]
    norm_path = unwrapped.replace("\\", "/")
    root_resolved = repo_root.resolve()
    if Path(norm_path).is_absolute():
        candidates = [Path(norm_path)]
    else:
        candidates = [
            repo_root / norm_path,
            script_path.parent / norm_path,
            repo_root / "mssql-odbc" / norm_path,
        ]
        for subdir in extra_dirs:
            norm_dir = subdir.replace("\\", "/")
            if norm_dir and not re.search(r'[$"\'`]|\$\{\{', norm_dir):
                candidates.append(repo_root / norm_dir / norm_path)
                candidates.append(script_path.parent / norm_dir / norm_path)
    existing: list[Path] = []
    seen_paths: set[Path] = set()
    for cand in candidates:
        try:
            cand_res = cand.resolve()
        except OSError:
            continue
        if cand_res not in seen_paths and cand_res.is_relative_to(root_resolved) and cand_res.is_file():
            seen_paths.add(cand_res)
            existing.append(cand_res)
    if not existing:
        return [f"--config file {raw_arg!r} is missing or outside repo root; cannot verify full LTO"]

    reasons: list[str] = []
    for resolved in existing:
        rel_cfg = resolved.relative_to(root_resolved).as_posix()
        reasons.extend(_audit_cargo_config_toml_path(resolved, rel_cfg))
    return reasons


def _discover_implicit_cargo_configs(root: Path) -> list[Path]:
    """Return auto-loaded `.cargo/config*` and CI `.cargo/config*.toml` files on mssqlodbc's ancestor chain."""
    found: list[Path] = []
    root_cargo = root / ".cargo"
    if root_cargo.is_dir():
        for path in sorted(root_cargo.iterdir()):
            if path.is_file() and (path.name == "config" or fnmatch.fnmatchcase(path.name, "config*.toml")):
                found.append(path)
    for dirname in ("mssql-odbc", "mssql-odbc-bench"):
        base = root / dirname
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*")):
            if not path.is_file() or path.parent.name != ".cargo":
                continue
            if any(part in _ODBC_LTO_SKIP_PARTS for part in path.relative_to(root).parts):
                continue
            if path.name == "config" or fnmatch.fnmatchcase(path.name, "config*.toml"):
                found.append(path)
    return found


def _has_disallowed_cargo_template_expr(tokens: list[str]) -> bool:
    """True when a `cargo` invocation embeds `${{ ... }}` outside `--target`."""
    for idx, tok in enumerate(tokens):
        if "${{" not in tok:
            continue
        prev = tokens[idx - 1] if idx > 0 else ""
        if prev == "--target" or tok.startswith("--target="):
            continue
        return True
    return False


def _token_covers_allowlisted_release_driver(tok: str) -> bool:
    """True when a copy/archive arg in an allowlisted workspace script covers target/release."""
    if tok.startswith("-"):
        return False
    norm = posixpath.normpath(tok.strip().replace("\\", "/"))
    low = norm.lower()
    if "mssqlodbc" in low or "cargo_target_dir" in low or low in ("/", "/workspace"):
        return True
    if low.startswith("/workspace/"):
        low = posixpath.normpath(low[len("/workspace/") :])
    return (
        low in (".", "target")
        or bool(_TARGET_RELEASE_DIR_RE.match(low))
        or _is_target_triple_dir(low)
        or low.endswith("/target")
    )


def _find_release_staging_copies(lines: list[tuple[int, str]]) -> list[tuple[int, str]]:
    """Return `(line_no, segment)` for copy/archive commands whose source covers `target`, `/workspace`, or `mssqlodbc`."""
    hits: list[tuple[int, str]] = []
    for line_no, text in lines:
        for seg in re.split(r"[;&|\n]+", text):
            parts = [p.strip("\"'") for p in seg.split()]
            if not parts or not _STAGE_COPY_CMD_RE.match(parts[0]):
                continue
            cmd = parts[0].lower()
            args = parts[1:]
            if cmd in ("tar", "zip"):
                sources = [a for a in args if not a.startswith("-")]
            else:
                has_explicit_dest = any(
                    a in ("-t", "--target-directory")
                    or a.startswith("--target-directory=")
                    or a.lower() in ("-destination", "-dest")
                    for a in args
                )
                sources = []
                i = 0
                while i < len(args):
                    a = args[i]
                    if a in ("-t", "--target-directory") or a.lower() in ("-destination", "-dest"):
                        i += 2
                        continue
                    if not a.startswith("-"):
                        sources.append(a)
                    i += 1
                if not has_explicit_dest and len(sources) >= 2:
                    sources = sources[:-1]
            if any(_token_covers_allowlisted_release_driver(t) for t in sources):
                hits.append((line_no, seg.strip()))
    return hits


def audit_mssqlodbc_release_lto_builds(root: Path) -> tuple[int, list[str]]:
    """Dialect-agnostic fail-closed audit for release `mssqlodbc` builds across pipeline/scripts/ODBC trees.

    Threat model: catches accidental un-LTO'd `mssqlodbc` release build invocations
    in repository scripts and Azure Pipelines YAML; runtime compiler flags are
    authoritatively verified by `RUSTC_WORKSPACE_WRAPPER` in
    `.pipeline/scripts/containerized-odbc-swap-build.sh`.
    """
    violations: list[str] = []
    scanned = 0
    for cfg_path in _discover_implicit_cargo_configs(root):
        scanned += 1
        rel_cfg = cfg_path.relative_to(root).as_posix()
        for reason in _audit_cargo_config_toml_path(cfg_path, rel_cfg):
            violations.append(f"{rel_cfg}: {reason}")
    for dirname in _ODBC_LTO_SCAN_DIRS:
        base = root / dirname
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*")):
            if not path.is_file() or path.suffix.lower() not in _ODBC_LTO_SCAN_EXTS:
                continue
            rel_parts = path.relative_to(root).parts
            if any(part in _ODBC_LTO_SKIP_PARTS for part in rel_parts):
                continue
            scanned += 1
            rel_path = path.relative_to(root).as_posix()
            is_odbc_dir = rel_parts[0] in ("mssql-odbc", "mssql-odbc-bench")

            yaml_data: object = None
            if path.suffix.lower() in (".yml", ".yaml"):
                try:
                    yaml_data = yaml.safe_load(path.read_text(encoding="utf-8"))
                except yaml.YAMLError as err:
                    violations.append(f"{rel_path}: failed to parse YAML ({err})")
                    continue
                script_blocks = _extract_yaml_script_blocks(yaml_data)
            else:
                script_blocks = [
                    (
                        "file",
                        path.read_text(encoding="utf-8", errors="replace"),
                        path.suffix.lower() == ".ps1",
                        False,
                        [],
                    )
                ]

            allowlisted_expected = _ODBC_LTO_WORKSPACE_ALLOWLIST.get(rel_path)
            allowlisted_hits = 0
            prepared = [
                (label, _collapse_continuations(text, is_ps1=is_ps1), is_ps1, in_odbc_wd, env_pairs)
                for label, text, is_ps1, in_odbc_wd, env_pairs in script_blocks
            ]
            file_has_odbc_context = is_odbc_dir or any(
                in_odbc_wd or any(_ODBC_CONTEXT_RE.search(line) for _, line in lines)
                for _, lines, _, in_odbc_wd, _ in prepared
            )
            file_targets = tuple(
                dict.fromkeys(
                    tgt
                    for _, lines, is_ps1, _, _ in prepared
                    for _, tokens in _extract_cargo_commands(lines, is_ps1=is_ps1)
                    for parsed_cmd in (_parse_cargo_invocation(tokens),)
                    if parsed_cmd is not None
                    for tgt in parsed_cmd["targets"]  # type: ignore[union-attr]
                    if tgt and not _is_unresolved_selector(tgt)
                )
            )
            file_stages_release = (
                (
                    yaml_data is not None
                    and bool(
                        audit_unpublished_workspace_container_template(
                            yaml_data, extra_targets=file_targets
                        )
                    )
                )
                or any(_find_release_staging_copies(lines) for _, lines, _, _, _ in prepared)
            )
            file_can_build_or_stage_odbc = (
                file_has_odbc_context
                or file_stages_release
                or "odbc" in rel_path.lower()
                or any(_CARGO_TOKEN_RE.search(line) for _, lines, _, _, _ in prepared for _, line in lines)
            )

            for label, lines, is_ps1, in_odbc_wd, env_pairs in prepared:
                if label in _YAML_SCRIPT_KEYS and file_can_build_or_stage_odbc:
                    raw_block = "\n".join(line for _, line in lines)
                    if _WHOLE_SCRIPT_EXPR_RE.match(raw_block):
                        violations.append(
                            f"{rel_path} ({label}): whole-script template expression "
                            f"({raw_block.strip()!r}) is forbidden; inline the build command "
                            "so callers cannot substitute an un-LTO'd release build"
                        )
                if allowlisted_expected is not None:
                    for line_no, seg in _find_release_staging_copies(lines):
                        violations.append(
                            f"{rel_path}:{line_no}: allowlisted workspace check must not "
                            f"copy/stage target/ or release mssqlodbc artifacts ({seg!r})"
                        )

                for line_no, tokens in _extract_cargo_commands(lines, is_ps1=is_ps1):
                    parsed = _parse_cargo_invocation(tokens)
                    if parsed is None:
                        continue
                    packages: list[str] = parsed["packages"]  # type: ignore[assignment]
                    excluded: list[str] = parsed["excluded_packages"]  # type: ignore[assignment]
                    manifests: list[str] = parsed["manifests"]  # type: ignore[assignment]
                    explicit_odbc_excluded = any(
                        _exclude_spec_excludes_mssqlodbc(p) for p in excluded
                    )
                    explicit_odbc_pkg = any(_pkg_spec_matches_mssqlodbc(p) for p in packages)
                    explicit_other_pkg = bool(packages) and not explicit_odbc_pkg
                    explicit_odbc_manifest = any(
                        _ODBC_MANIFEST_RE.search(m) or _is_unresolved_selector(m)
                        for m in manifests
                    )
                    explicit_non_odbc_crate_manifest = (
                        bool(manifests)
                        and not explicit_odbc_manifest
                        and not any(_is_workspace_root_manifest(m) for m in manifests)
                    )
                    if explicit_odbc_pkg or explicit_odbc_manifest:
                        applies_to_odbc = True
                    elif bool(parsed["is_workspace"]):
                        applies_to_odbc = not explicit_odbc_excluded
                    elif explicit_odbc_excluded or explicit_other_pkg or explicit_non_odbc_crate_manifest:
                        applies_to_odbc = False
                    else:
                        applies_to_odbc = file_stages_release or file_has_odbc_context or in_odbc_wd
                    if not applies_to_odbc:
                        continue

                    rendered = " ".join(tokens)
                    if _has_disallowed_cargo_template_expr(tokens):
                        violations.append(
                            f"{rel_path}:{line_no} ({label}): parameterized Cargo flags/selectors "
                            f"inside an mssqlodbc invocation are forbidden ({rendered!r})"
                        )
                        continue
                    if not parsed["is_release"]:
                        continue

                    subcmd = parsed["subcmd"]
                    cmd_tokens = parsed["tokens"]
                    cd_dirs = tuple(
                        dict.fromkeys(
                            m.group(1) or m.group(2) or m.group(3)
                            for _, ltext in lines
                            for m in _CD_DIR_RE.finditer(ltext)
                        )
                    )
                    for cfg_arg in parsed["config_args"]:  # type: ignore[union-attr]
                        for reason in _audit_cargo_config_file(
                            cfg_arg,
                            path,
                            root,
                            in_odbc_wd=in_odbc_wd or is_odbc_dir,
                            extra_dirs=cd_dirs,
                        ):
                            violations.append(f"{rel_path}:{line_no} ({label}): {reason}")
                    if subcmd in ("build", "b"):
                        if allowlisted_expected is not None and cmd_tokens == allowlisted_expected:
                            allowlisted_hits += 1
                            if allowlisted_hits > 1:
                                violations.append(
                                    f"{rel_path}:{line_no}: duplicate allowlisted release "
                                    f"`cargo build` ({rendered!r}); only one occurrence is permitted"
                                )
                            continue
                        violations.append(
                            f"{rel_path}:{line_no} ({label}): unguarded release `cargo build` "
                            f"for mssqlodbc ({rendered!r}); use `cargo rustc --release --lib --crate-type cdylib`"
                        )
                    elif subcmd == "rustc":
                        cargo_cts: list[str] = parsed["cargo_crate_types"]  # type: ignore[assignment]
                        rustc_cts: list[str] = parsed["rustc_crate_types"]  # type: ignore[assignment]
                        if (
                            not parsed["has_lib"]
                            or set(cargo_cts) != {"cdylib"}
                            or any(ct != "cdylib" for ct in rustc_cts)
                        ):
                            violations.append(
                                f"{rel_path}:{line_no} ({label}): release `cargo rustc` for "
                                f"mssqlodbc must specify `--lib` and exclusive Cargo `--crate-type cdylib` "
                                f"before `--` ({rendered!r})"
                            )

            # Fail closed on any degraded LTO override in every scanned pipeline/script
            # file (catches cross-step `##vso[task.setvariable]` and caller-delegated
            # env overrides before invoking a separate helper script).
            for label, lines, _, _, env_pairs in prepared:
                block_text = "\n".join(line for _, line in lines)
                for reason in _find_degraded_lto_in_text(block_text):
                    violations.append(f"{rel_path} ({label}): {reason}")
                for reason in _find_degraded_lto_in_yaml_env(env_pairs):
                    violations.append(f"{rel_path} ({label}): {reason}")
    return scanned, violations


def _normalize_ado_source_path(raw_path: str) -> str | None:
    """Return a repo-relative POSIX path if `raw_path` covers or lies inside sources, else None."""
    norm = raw_path.strip().replace("\\", "/")
    # `$(Pipeline.Workspace)` and `$(Agent.BuildDirectory)` are ancestors of `$(Build.SourcesDirectory)`.
    for ancestor in ("$(Pipeline.Workspace)", "$(Agent.BuildDirectory)"):
        if norm.rstrip("/") == ancestor:
            return "."
    for prefix in ("$(Build.SourcesDirectory)", "$(System.DefaultWorkingDirectory)"):
        if norm.rstrip("/") == prefix:
            return "."
        if norm.startswith(prefix + "/"):
            norm = norm[len(prefix) + 1 :]
            break
    else:
        if norm.startswith("$(") or norm.startswith("/") or re.match(r"^[A-Za-z]:/", norm):
            return None
    norm = posixpath.normpath(norm)
    return norm or "."


def _path_covers_release_driver(rel_path: str) -> bool:
    """True when `rel_path` is or is an ancestor/descendant of `target/[<triple>/]release` or names mssqlodbc."""
    low = posixpath.normpath(rel_path).lower()
    if "mssqlodbc" in low:
        return True
    return (
        low in (".", "target")
        or bool(_TARGET_RELEASE_DIR_RE.match(low))
        or _is_target_triple_dir(low)
    )


def _glob_matches_posix(path: str, pattern: str) -> bool:
    """Match a POSIX relative path against an Azure Pipelines minimatch-style glob."""
    pat = posixpath.normpath(pattern.strip().replace("\\", "/"))
    if not pat or pat == ".":
        return False
    # Exact directory prefix (e.g. `target/release`) matches files inside it too.
    if path == pat or path.startswith(pat + "/"):
        return True
    parts: list[str] = []
    i = 0
    while i < len(pat):
        if pat[i : i + 3] == "**/":
            parts.append("(?:[^/]+/)*")
            i += 3
        elif pat[i : i + 2] == "**":
            parts.append(".*")
            i += 2
        elif pat[i] == "*":
            parts.append("[^/]*")
            i += 1
        elif pat[i] == "?":
            parts.append("[^/]")
            i += 1
        elif pat[i] == "[":
            end = pat.find("]", i + 1)
            if end == -1:
                parts.append(re.escape(pat[i]))
                i += 1
            else:
                cls = pat[i + 1 : end]
                if cls.startswith("!"):
                    cls = "^" + cls[1:]
                parts.append(f"[{cls}]")
                i = end + 1
        else:
            parts.append(re.escape(pat[i]))
            i += 1
    return re.fullmatch("".join(parts), path, re.IGNORECASE) is not None


def _copy_files_covers_release_driver(
    source_rel: str, contents: str, *, extra_targets: tuple[str, ...] = ()
) -> bool:
    """True when a CopyFiles SourceFolder + Contents can match any native or cross-target release mssqlodbc binary."""
    low = posixpath.normpath(source_rel).lower()
    triples = tuple(dict.fromkeys((*_COMMON_TARGET_TRIPLES, *(t.lower() for t in extra_targets))))
    if low == ".":
        rel_probes = [f"target/release/{name}" for name in _RELEASE_DRIVER_BASENAMES] + [
            f"target/{triple}/release/{name}"
            for triple in triples
            for name in _RELEASE_DRIVER_BASENAMES
        ]
    elif low == "target":
        rel_probes = [f"release/{name}" for name in _RELEASE_DRIVER_BASENAMES] + [
            f"{triple}/release/{name}"
            for triple in triples
            for name in _RELEASE_DRIVER_BASENAMES
        ]
    elif re.fullmatch(r"target/(?:[^/]+/)?release", low):
        rel_probes = list(_RELEASE_DRIVER_BASENAMES)
    elif _is_target_triple_dir(low):
        rel_probes = [f"release/{name}" for name in _RELEASE_DRIVER_BASENAMES]
    elif _TARGET_RELEASE_DIR_RE.match(low) and "mssqlodbc" in low:
        rel_probes = [posixpath.basename(low)]
    else:
        rel_probes = []
    if not rel_probes:
        return False
    patterns = [line.strip() for line in contents.splitlines() if line.strip()]
    if not patterns:
        patterns = ["**"]
    # Evaluate positive/negative minimatch patterns in order.
    for probe in rel_probes:
        matched = False
        for pat in patterns:
            if pat.startswith("!"):
                if _glob_matches_posix(probe, pat[1:]):
                    matched = False
            elif _glob_matches_posix(probe, pat):
                matched = True
        if matched:
            return True
    return False


def audit_unpublished_workspace_container_template(
    template_data: object, *, extra_targets: tuple[str, ...] = ()
) -> list[str]:
    """Verify a workspace-build template never publishes or stages `target/release` or `mssqlodbc`."""
    violations: list[str] = []

    def walk(node: object, inherited_is_ps1: bool = False) -> None:
        if isinstance(node, list):
            for item in node:
                walk(item, inherited_is_ps1)
            return
        if not isinstance(node, dict):
            return
        node_is_ps1 = _task_uses_powershell(node, inherited_is_ps1)
        # Azure Pipelines shorthand `- publish: <path>` step.
        shorthand_publish = node.get("publish")
        if isinstance(shorthand_publish, str):
            rel = _normalize_ado_source_path(shorthand_publish)
            if rel is not None and _path_covers_release_driver(rel):
                violations.append(
                    f"publish shorthand {shorthand_publish!r} covers target/release or mssqlodbc"
                )
        task = node.get("task")
        if isinstance(task, str) and task.startswith(_PUBLISH_TASK_PREFIXES):
            inputs = node.get("inputs") or {}
            if isinstance(inputs, dict):
                if task.startswith("CopyFiles@"):
                    # CopyFiles defaults omitted SourceFolder to $(Build.SourcesDirectory)
                    # and omitted Contents to `**`.
                    raw_src = inputs.get("SourceFolder")
                    src_str = raw_src if isinstance(raw_src, str) and raw_src.strip() else "$(Build.SourcesDirectory)"
                    contents_raw = inputs.get("Contents")
                    contents = str(contents_raw) if contents_raw is not None else "**"
                    rel = _normalize_ado_source_path(src_str)
                    if rel is not None and _copy_files_covers_release_driver(
                        rel, contents, extra_targets=extra_targets
                    ):
                        violations.append(
                            f"{task} SourceFolder={src_str!r} Contents={contents!r} "
                            "can copy release mssqlodbc driver"
                        )
                else:
                    found_path_input = False
                    for key in _PUBLISH_PATH_INPUTS:
                        raw = inputs.get(key)
                        if not isinstance(raw, str):
                            continue
                        found_path_input = True
                        rel = _normalize_ado_source_path(raw)
                        if rel is not None and _path_covers_release_driver(rel):
                            violations.append(
                                f"{task} input {key}={raw!r} covers target/release or mssqlodbc"
                            )
                    # PublishPipelineArtifact defaults omitted targetPath/path to $(Pipeline.Workspace).
                    if not found_path_input and task.startswith("PublishPipelineArtifact@"):
                        violations.append(
                            f"{task} omits targetPath/path (defaults to $(Pipeline.Workspace), covering target/release)"
                        )
        for key in _YAML_SCRIPT_KEYS:
            val = node.get(key)
            if isinstance(val, str):
                key_is_ps1 = key in ("pwsh", "powershell", "Inline") or node_is_ps1
                for line_no, text in _collapse_continuations(val, is_ps1=key_is_ps1):
                    low = text.lower().replace("\\", "/")
                    if (
                        "mssqlodbc.so" in low
                        or "libmssqlodbc" in low
                        or re.search(r"target/(?:[^/\s\"']+/)?release\b", low)
                    ):
                        violations.append(
                            f"{key} line {line_no} references release driver path ({text!r})"
                        )
                    elif "artifactstagingdirectory" in low and re.search(
                        r"(?:^|[\s/])target(?:$|[\s/\"'])", low
                    ):
                        violations.append(
                            f"{key} line {line_no} stages target/ into ArtifactStagingDirectory ({text!r})"
                        )
        for key, val in node.items():
            if key not in _YAML_SCRIPT_KEYS and isinstance(val, (dict, list)):
                walk(val, node_is_ps1)

    walk(template_data)
    return violations


def test_repo_has_no_unguarded_mssqlodbc_release_builds():
    scanned, violations = audit_mssqlodbc_release_lto_builds(_ROOT)
    assert scanned >= 50, f"Expected scanner to walk pipeline/scripts/ODBC trees, got {scanned}"
    assert violations == [], "\n".join(violations)

    # Confirm the sole allowlisted unpublished workspace-build template never publishes target/release.
    container_template = load_template("build-template-container.yml")
    pub_violations = audit_unpublished_workspace_container_template(container_template)
    assert pub_violations == [], "\n".join(pub_violations)


@pytest.mark.parametrize(
    ("rel_path", "content", "expect_violation"),
    [
        (
            ".pipeline/templates/new-odbc.yml",
            "steps:\n  - script: |\n      cargo build --release -p mssqlodbc\n",
            True,
        ),
        (
            ".pipeline/templates/folded-yaml-bypass.yml",
            "steps:\n  - script: >-\n      cargo build\n      --release\n      -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/short-r-flag.sh",
            "cargo build -r -p mssqlodbc\nbash mssql-odbc/scripts/finalize-artifact.sh release\n",
            True,
        ),
        (
            "scripts/global-locked-flag.sh",
            "cargo --locked build --release -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/cd-without-finalize.sh",
            "cd mssql-odbc && cargo build --release && cp ../target/release/libmssqlodbc.so /drop/\n",
            True,
        ),
        (
            "scripts/new-odbc.sh",
            "cargo build \\\n  --release \\\n  --manifest-path mssql-odbc/Cargo.toml\n",
            True,
        ),
        (
            ".pipeline/templates/new-win-odbc.yml",
            "steps:\n  - pwsh: |\n      cargo build --release `\n        --package mssqlodbc\n",
            True,
        ),
        (
            "scripts/new-odbc.ps1",
            "cargo build --profile=release `\n  -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/new-finalize.sh",
            "cd mssql-odbc && cargo build --profile release\n"
            "bash scripts/finalize-artifact.sh release\n",
            True,
        ),
        (
            "mssql-odbc/scripts/new-helper.sh",
            "cargo build --release\n",
            True,
        ),
        (
            ".pipeline/scripts/missing-crate-type.sh",
            "cargo rustc --release -p mssqlodbc --lib\n",
            True,
        ),
        (
            ".pipeline/scripts/missing-lib.sh",
            "cargo rustc --release -p mssqlodbc --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/scripts/poisoned-rlib.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib --crate-type rlib\n",
            True,
        ),
        (
            ".pipeline/scripts/poisoned-staticlib.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib --crate-type staticlib\n",
            True,
        ),
        (
            ".pipeline/scripts/comma-rlib.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type=cdylib,rlib\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-rustc-arg.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- -C lto=off\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-joined-thin.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- -Clto=thin\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-false-no-n.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- -C lto=false\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-no.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- -Clto=no\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-n.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- -C lto=n\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-codegen-spaced.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- --codegen lto=off\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-codegen-eq.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- --codegen=lto=thin\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-pos-then-off.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- -C lto -C lto=off\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-cargo-config.sh",
            "cargo --config 'profile.release.lto=\"thin\"' rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-inline-env.sh",
            "CARGO_PROFILE_RELEASE_LTO=false cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/scripts/degraded-lto-export-rustflags.sh",
            'export RUSTFLAGS="-C lto=thin"\ncargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n',
            True,
        ),
        (
            ".pipeline/templates/degraded-lto-yaml-env.yml",
            "steps:\n  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
            "    env:\n      CARGO_PROFILE_RELEASE_LTO: off\n",
            True,
        ),
        (
            "scripts/ps-nospace-env-rustflags.ps1",
            "$env:RUSTFLAGS='-Clto=thin'\ncargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/post-dashdash-crate-type.sh",
            "cargo rustc --release -p mssqlodbc --lib -- --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/post-dashdash-crate-type-eq.sh",
            "cargo rustc --release -p mssqlodbc --lib -- --crate-type=cdylib\n",
            True,
        ),
        (
            "scripts/workspace-manifest-with-pkg.sh",
            "cargo build -r -p mssqlodbc --manifest-path Cargo.toml\n"
            "bash mssql-odbc/scripts/finalize-artifact.sh release\n",
            True,
        ),
        (
            "scripts/workspace-manifest-with-pkg-standalone.sh",
            "cargo build --release -p mssqlodbc --manifest-path Cargo.toml\n",
            True,
        ),
        (
            "scripts/cd-odbc-current-dir-manifest.sh",
            "cd mssql-odbc && cargo build --release --manifest-path Cargo.toml\n",
            True,
        ),
        (
            "scripts/versioned-pkg-spec.sh",
            "cargo build --release -p mssqlodbc@0.1.0\n",
            True,
        ),
        (
            "scripts/wrapped-bash-c.sh",
            "bash -c 'cargo build --release -p mssqlodbc'\n",
            True,
        ),
        (
            "scripts/wrapped-sh-c-cd.sh",
            "sh -ec 'cd mssql-odbc && cargo build --release'\n",
            True,
        ),
        (
            "scripts/wrapped-docker-run.sh",
            "docker run --rm -v $PWD:/workspace ubuntu:22.04 cargo build --release -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/wrapped-docker-exec.sh",
            "docker exec -w /workspace/mssql-odbc builder cargo build --release\n",
            True,
        ),
        (
            ".pipeline/templates/wrapped-docker-cargo-run.yml",
            "steps:\n  - script: |\n"
            "      bash .pipeline/scripts/docker-cargo-run.sh --rm -v $PWD:/workspace ubuntu:22.04 "
            "cargo build --release -p mssqlodbc\n",
            True,
        ),
        (
            ".pipeline/templates/wrapped-docker-cargo-run-nested-bash.yml",
            "steps:\n  - script: |\n"
            "      bash .pipeline/scripts/docker-cargo-run.sh --rm -e CARGO_PROFILE_RELEASE_LTO=off "
            "ubuntu:22.04 bash -c 'cargo rustc --release -p mssqlodbc --lib --crate-type cdylib'\n",
            True,
        ),
        (
            "scripts/wrapped-pwsh-command.ps1",
            "pwsh -NoProfile -Command \"cargo build --release -p mssqlodbc\"\n",
            True,
        ),
        (
            "scripts/wrapped-cmd-c.ps1",
            "cmd /c cargo build --release -p mssqlodbc\n",
            True,
        ),
        (
            ".pipeline/templates/wrapped-docker-cargo-run-good.yml",
            "steps:\n  - script: |\n"
            "      bash .pipeline/scripts/docker-cargo-run.sh --rm -v $PWD:/workspace ubuntu:22.04 "
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            ".pipeline/scripts/containerized-build.sh",
            "cargo build --frozen --release\n"
            "bash mssql-odbc/scripts/finalize-artifact.sh release\n"
            "cp -r target /workspace/drop/\n",
            True,
        ),
        (
            ".pipeline/scripts/containerized-build.sh",
            "cargo build --frozen --release\n"
            "bash mssql-odbc/scripts/finalize-artifact.sh release\n"
            "cp -a target/. /workspace/drop/\n",
            True,
        ),
        (
            ".pipeline/scripts/containerized-build.sh",
            "cargo build --frozen --release\n"
            "bash mssql-odbc/scripts/finalize-artifact.sh release\n"
            "cp -r /workspace /drop/\n",
            True,
        ),
        (
            "scripts/encoded-rustflags-ctrl-escape.sh",
            "CARGO_ENCODED_RUSTFLAGS=$'-C\\^_lto=off' "
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/encoded-rustflags-unicode-escape.sh",
            "CARGO_ENCODED_RUSTFLAGS=$'-C\\U0000001flto=off' "
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/templates/cross-step-setvariable-lto-off.yml",
            "steps:\n"
            "  - script: echo '##vso[task.setvariable variable=RUSTFLAGS]-Clto=off'\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/templates/cross-step-setvariable-profile-lto-false.yml",
            "steps:\n"
            "  - script: echo '##vso[task.setvariable variable=CARGO_PROFILE_RELEASE_LTO]false'\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/templates/cross-step-setvariable-profile-lto-true-valid.yml",
            "steps:\n"
            "  - script: echo '##vso[task.setvariable variable=CARGO_PROFILE_RELEASE_LTO]true'\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            ".pipeline/templates/cross-step-setvariable-profile-lto-attr-fat-valid.yml",
            "steps:\n"
            "  - script: echo '##vso[task.setvariable variable=CARGO_PROFILE_RELEASE_LTO;isOutput=true]fat'\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            ".pipeline/templates/variable-only-lto-off.yml",
            "variables:\n"
            "  CARGO_PROFILE_RELEASE_LTO: 'off'\n",
            True,
        ),
        (
            ".pipeline/templates/variable-only-lto-true-valid.yml",
            "variables:\n"
            "  CARGO_PROFILE_RELEASE_LTO: 'true'\n",
            False,
        ),
        (
            ".cargo/config.toml",
            "[profile.release]\nlto = false\n",
            True,
        ),
        (
            ".cargo/config.ci.toml",
            '[profile.release]\nlto = "thin"\n',
            True,
        ),
        (
            ".cargo/config.toml",
            '[profile.release]\nlto = "fat"\n',
            False,
        ),
        (
            ".pipeline/scripts/valid-lto-on.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -- -Clto=on\n",
            False,
        ),
        (
            "scripts/echo-chained-bypass.sh",
            'echo "building" && cargo build --release -p mssqlodbc\n',
            True,
        ),
        (
            "scripts/echo-quoted-hash-bypass.sh",
            'echo "Building #1 release driver" && cargo build --release -p mssqlodbc\n',
            True,
        ),
        (
            ".pipeline/templates/powershell-task-backtick.yml",
            "steps:\n  - task: PowerShell@2\n    inputs:\n      targetType: inline\n"
            "      script: |\n        cargo build `\n          --release `\n          -p mssqlodbc\n",
            True,
        ),
        (
            ".pipeline/templates/azurecli-pscore-backtick.yml",
            "steps:\n  - task: AzureCLI@2\n    inputs:\n      scriptType: pscore\n"
            "      inlineScript: |\n        cargo build `\n          --release `\n          -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/echo-background-amp-bypass.sh",
            "echo preparing & cargo build --release -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/redirect-2-to-1-valid.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib 2>&1\n",
            False,
        ),
        (
            "scripts/conditional-if-arm-degrades-lto.sh",
            'if [ "$FAST" = 1 ]; then export CARGO_PROFILE_RELEASE_LTO=off; '
            "else export CARGO_PROFILE_RELEASE_LTO=true; fi\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/conditional-else-arm-degrades-lto.sh",
            'if [ "$FAST" = 1 ]; then export CARGO_PROFILE_RELEASE_LTO=true; '
            "else export CARGO_PROFILE_RELEASE_LTO=off; fi\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/wrapped-docker-inner-export-off.sh",
            "docker run -e CARGO_PROFILE_RELEASE_LTO=true ubuntu:22.04 "
            "bash -c 'source ~/.cargo/env; export CARGO_PROFILE_RELEASE_LTO=off; "
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -v'\n",
            True,
        ),
        (
            "scripts/wrapped-docker-outer-off-monotonic.sh",
            "docker run -e CARGO_PROFILE_RELEASE_LTO=off ubuntu:22.04 "
            "bash -c 'export CARGO_PROFILE_RELEASE_LTO=true; "
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib'\n",
            True,
        ),
        (
            "scripts/wrapped-docker-outer-off-unset-monotonic.sh",
            "docker run -e CARGO_PROFILE_RELEASE_LTO=off ubuntu:22.04 "
            "bash -c 'unset CARGO_PROFILE_RELEASE_LTO; "
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib'\n",
            True,
        ),
        (
            "scripts/bash-rm-does-not-clear-env.sh",
            "export CARGO_PROFILE_RELEASE_LTO=off; rm -f env:CARGO_PROFILE_RELEASE_LTO; "
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-remove-item-monotonic.ps1",
            "$env:CARGO_PROFILE_RELEASE_LTO='off'\n"
            "Remove-Item Env:CARGO_PROFILE_RELEASE_LTO\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-set-item-positional-dash-value.ps1",
            "Set-Item Env:RUSTFLAGS '-Clto=thin'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-si-named-params-dash-value.ps1",
            "si -Path Env:RUSTFLAGS -Value '-C lto=off'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-set-item-valid-full-lto.ps1",
            "Set-Item Env:RUSTFLAGS '-C lto=on'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            "scripts/ps-mixed-case-env-rustflags.ps1",
            "$env:rustflags='-Clto=thin'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-mixed-case-env-valid-on.ps1",
            "$env:RustFlags='-C lto=on'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            "scripts/cmdsub-unquoted.sh",
            "artifact=$(cargo build --release -p mssqlodbc)\n",
            True,
        ),
        (
            "scripts/cmdsub-double-quoted.sh",
            'artifact="$(cargo build --release -p mssqlodbc)"\n',
            True,
        ),
        (
            "scripts/multiline-bash-c-single-cd.sh",
            "bash -c 'cd mssql-odbc\ncargo build --release'\n",
            True,
        ),
        (
            "scripts/multiline-bash-c-double-cd.sh",
            'bash -c "cd mssql-odbc\ncargo build --release"\n',
            True,
        ),
        (
            "scripts/multiline-bash-c-single-lto-off.sh",
            "bash -c 'export CARGO_PROFILE_RELEASE_LTO=off\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib'\n",
            True,
        ),
        (
            "scripts/multiline-bash-c-double-lto-off.sh",
            'bash -c "export CARGO_PROFILE_RELEASE_LTO=off\n'
            'cargo rustc --release -p mssqlodbc --lib --crate-type cdylib"\n',
            True,
        ),
        (
            ".pipeline/templates/conditional-yaml-env-lto-off.yml",
            "steps:\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
            "    env:\n"
            "      ${{ if eq(parameters.fast, true) }}:\n"
            "        CARGO_PROFILE_RELEASE_LTO: off\n",
            True,
        ),
        (
            ".pipeline/templates/conditional-yaml-vars-lto-off.yml",
            "variables:\n"
            "  ${{ if eq(parameters.fast, true) }}:\n"
            "    CARGO_PROFILE_RELEASE_LTO: thin\n"
            "steps:\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/config-build-rustflags-array-off.sh",
            "cargo --config 'build.rustflags=[\"-C\",\"lto=off\"]' "
            "rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/config-target-rustflags-array-thin.sh",
            "cargo --config 'target.x86_64-unknown-linux-gnu.rustflags=[\"-C\",\"lto=thin\"]' "
            "rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/config-build-rustflags-array-fat-valid.sh",
            "cargo --config 'build.rustflags=[\"-C\",\"lto=fat\"]' "
            "rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            "scripts/cargo-build-rustflags-off.sh",
            'CARGO_BUILD_RUSTFLAGS="-C lto=off" '
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/cargo-target-rustflags-thin.sh",
            'CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-Clto=thin" '
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/cargo-build-rustflags-fat-valid.sh",
            'CARGO_BUILD_RUSTFLAGS="-C lto=fat" '
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            "scripts/ps-rustflags-plus-eq-spaced.ps1",
            "$env:RUSTFLAGS += ' -Clto=off'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-rustflags-plus-eq-nospace.ps1",
            "$env:RUSTFLAGS+='-Clto=off'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-lowercase-profile-lto-off.ps1",
            "$env:cargo_profile_release_lto='off'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-set-item-reversed-value-path.ps1",
            "Set-Item -Value off -Path Env:CARGO_PROFILE_RELEASE_LTO\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/ps-si-trailing-colon-value.ps1",
            "si -Path Env:RUSTFLAGS -Value: '-Clto=thin'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/quoted-cargo-single.ps1",
            "& 'cargo' build --release -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/quoted-cargo-double-degraded.sh",
            '"cargo" rustc --release -p mssqlodbc --lib --crate-type cdylib -- -Clto=thin\n',
            True,
        ),
        (
            "scripts/quoted-cargo-full-path-unix.sh",
            '"/tmp/cargo" build --release -p mssqlodbc\n',
            True,
        ),
        (
            "scripts/quoted-cargo-path-with-spaces.ps1",
            "& 'C:\\Program Files\\Rust\\bin\\cargo.exe' build --release -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/quoted-cargo-valid.ps1",
            "& 'cargo' rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            "scripts/workspace-release-build-and-stage.sh",
            'cargo build --workspace --release\ncp -r target/release "$DROP_DIR/"\n',
            True,
        ),
        (
            "scripts/workspace-release-with-member-manifest.sh",
            'cargo build --workspace --release --manifest-path mssql-tds/Cargo.toml\n'
            'cp -r target/release "$DROP_DIR/"\n',
            True,
        ),
        (
            "scripts/workspace-release-with-member-pkg.sh",
            'cargo build --workspace --release -p mssql-tds\n'
            'cp -r target/release "$DROP_DIR/"\n',
            True,
        ),
        (
            "scripts/workspace-release-versioned-exclude-mismatch.sh",
            'cargo build --workspace --release --exclude=mssqlodbc@0.0.1\n'
            'cp -r target/release "$DROP_DIR/"\n',
            True,
        ),
        (
            "scripts/member-only-release-valid.sh",
            'cargo build --release -p mssql-tds\n'
            'cp -r target/release "$DROP_DIR/"\n',
            False,
        ),
        (
            "scripts/unpackaged-release-build-and-stage.sh",
            'cargo build --release\ncp -r target/release "$DROP_DIR/"\n',
            True,
        ),
        (
            "scripts/workspace-release-excluding-odbc-valid.sh",
            'cargo build --workspace --release --exclude mssqlodbc\ncp -r target/release "$DROP_DIR/"\n',
            False,
        ),
        (
            "scripts/workspace-release-excluding-odbc-glob-valid.sh",
            "cargo build --workspace --release --exclude 'mssqlodb*'\n"
            'cp -r target/release "$DROP_DIR/"\n',
            False,
        ),
        (
            "scripts/pkg-glob-star-bypass.sh",
            "cargo build --release -p 'mssqlodb*'\n",
            True,
        ),
        (
            "scripts/pkg-glob-bracket-bypass.sh",
            "cargo build --release -p 'mssqlodb[c]'\n",
            True,
        ),
        (
            "scripts/escaped-quoted-pkg-in-bash-c.sh",
            'bash -c "cargo build --release -p \\"mssqlodbc\\""\n',
            True,
        ),
        (
            "scripts/escaped-quoted-manifest-in-bash-c.sh",
            'bash -c "cargo build --release --manifest-path \\"mssql-odbc/Cargo.toml\\""\n',
            True,
        ),
        (
            ".pipeline/templates/param-script-bad-default.yml",
            "parameters:\n"
            "  - name: buildCommand\n"
            "    type: string\n"
            "    default: cargo build --release -p mssqlodbc\n"
            "steps:\n"
            "  - script: ${{ parameters.buildCommand }}\n",
            True,
        ),
        (
            ".pipeline/templates/build-odbc-param-script-unresolved.yml",
            "parameters:\n"
            "  - name: buildCommand\n"
            "    type: string\n"
            "steps:\n"
            "  - script: ${{ parameters.buildCommand }}\n",
            True,
        ),
        (
            ".pipeline/templates/unrelated-whole-script-param-valid.yml",
            "parameters:\n"
            "  - name: command\n"
            "    type: string\n"
            "    default: echo hello\n"
            "steps:\n"
            "  - script: ${{ parameters.command }}\n",
            False,
        ),
        (
            "scripts/unresolved-profile-spaced.sh",
            'PROFILE=release\ncargo build --profile "$PROFILE" -p mssqlodbc\n',
            True,
        ),
        (
            "scripts/unresolved-profile-eq.sh",
            'PROFILE=release\ncargo build --profile="$PROFILE" -p mssqlodbc\n',
            True,
        ),
        (
            ".pipeline/templates/unresolved-profile-ado-macro.yml",
            "steps:\n"
            "  - script: cargo build --profile=$(buildProfile) -p mssqlodbc\n",
            True,
        ),
        (
            ".pipeline/templates/cross-target-release-copyfiles.yml",
            "steps:\n"
            "  - script: cargo build --release --target aarch64-apple-darwin\n"
            "  - task: CopyFiles@2\n"
            "    inputs:\n"
            "      SourceFolder: $(Build.SourcesDirectory)/target/aarch64-apple-darwin/release\n"
            "      Contents: '**/*.dylib'\n",
            True,
        ),
        (
            ".pipeline/templates/cross-target-x86-darwin-copyfiles.yml",
            "steps:\n"
            "  - script: cargo build --release --target x86_64-apple-darwin\n"
            "  - task: CopyFiles@2\n"
            "    inputs:\n"
            "      SourceFolder: $(Build.SourcesDirectory)/target\n"
            "      Contents: 'x86_64-apple-darwin/release/*.dylib'\n",
            True,
        ),
        (
            ".pipeline/templates/cross-target-triple-ancestor-publish-arm.yml",
            "steps:\n"
            "  - script: cargo build --release --target aarch64-apple-darwin\n"
            "  - publish: $(Build.SourcesDirectory)/target/aarch64-apple-darwin\n",
            True,
        ),
        (
            ".pipeline/templates/cross-target-triple-ancestor-publish-x86.yml",
            "steps:\n"
            "  - script: cargo build --release --target x86_64-apple-darwin\n"
            "  - task: PublishPipelineArtifact@1\n"
            "    inputs:\n"
            "      targetPath: $(Build.SourcesDirectory)/target/x86_64-apple-darwin\n",
            True,
        ),
        (
            ".pipeline/templates/cross-target-xml-only-valid.yml",
            "steps:\n"
            "  - script: cargo build --release --target x86_64-apple-darwin\n"
            "  - task: CopyFiles@2\n"
            "    inputs:\n"
            "      SourceFolder: $(Build.SourcesDirectory)/target/x86_64-apple-darwin/release\n"
            "      Contents: '**/*.xml'\n",
            False,
        ),
        (
            ".pipeline/templates/param-script-caller-bad.yml",
            "steps:\n"
            "  - template: build-odbc.yml\n"
            "    parameters:\n"
            "      buildCommand: cargo build --release -p mssqlodbc\n",
            True,
        ),
        (
            ".pipeline/templates/param-script-safe-default-still-rejected.yml",
            "parameters:\n"
            "  - name: buildCommand\n"
            "    type: string\n"
            "    default: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
            "steps:\n"
            "  - script: ${{ parameters.buildCommand }}\n",
            True,
        ),
        (
            ".pipeline/templates/param-nonscript-target-valid.yml",
            "parameters:\n"
            "  - name: target\n"
            "    type: string\n"
            "    default: x86_64-unknown-linux-gnu\n"
            "steps:\n"
            '  - script: cargo rustc --release --target "${{ parameters.target }}" -p mssqlodbc --lib --crate-type cdylib\n',
            False,
        ),
        (
            ".pipeline/templates/param-script-caller-good.yml",
            "steps:\n"
            "  - template: build-odbc.yml\n"
            "    parameters:\n"
            "      buildCommand: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            ".pipeline/templates/conditional-list-var-if-off.yml",
            "variables:\n"
            "  - name: CARGO_PROFILE_RELEASE_LTO\n"
            "    ${{ if eq(parameters.fast, true) }}:\n"
            "      value: 'off'\n"
            "    ${{ else }}:\n"
            "      value: 'true'\n"
            "steps:\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/templates/conditional-list-var-else-off.yml",
            "variables:\n"
            "  - name: CARGO_PROFILE_RELEASE_LTO\n"
            "    ${{ if eq(parameters.fast, true) }}:\n"
            "      value: 'true'\n"
            "    ${{ else }}:\n"
            "      value: 'off'\n"
            "steps:\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/templates/conditional-list-var-rustflags-thin.yml",
            "variables:\n"
            "  - name: RUSTFLAGS\n"
            "    ${{ if eq(parameters.fast, true) }}:\n"
            "      value: '-C lto=thin'\n"
            "    ${{ else }}:\n"
            "      value: '-C lto=fat'\n"
            "steps:\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            ".pipeline/templates/conditional-list-var-rustflags-valid.yml",
            "variables:\n"
            "  - name: CARGO_BUILD_RUSTFLAGS\n"
            "    ${{ if eq(parameters.fast, true) }}:\n"
            "      value: '-C lto=fat'\n"
            "    ${{ else }}:\n"
            "      value: '-C lto=on'\n"
            "steps:\n"
            "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        # Intentional dialect-agnostic fail-closed trade-off: any non-full `lto=...`
        # in a release-ODBC block is rejected regardless of shell env casing.
        (
            "scripts/posix-lowercase-rustflags-fail-closed.sh",
            "export rustflags='-Clto=thin'\n"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            True,
        ),
        (
            "scripts/wrapped-rustflags-on-to-thin.sh",
            "RUSTFLAGS=-Clto=on bash -c 'export RUSTFLAGS=\"-Clto=thin\"; "
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib'\n",
            True,
        ),
        (
            "scripts/wrapped-rustflags-valid-on.sh",
            "RUSTFLAGS=-Clto=on bash -c '"
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib'\n",
            False,
        ),
        (
            "scripts/toolchain-prefix-bypass.sh",
            "cargo +1.99.1 build --release -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/alias-b-bypass.sh",
            "cargo b --release -p mssqlodbc\n",
            True,
        ),
        (
            "scripts/ps-inline-block.ps1",
            "Invoke-Native { cargo build --release -p mssqlodbc}\n",
            True,
        ),
        (
            ".pipeline/templates/macro-target-bad.yml",
            'steps:\n  - script: |\n      cargo build --release --target "$(odbcTargetTriple)" -p mssqlodbc\n',
            True,
        ),
        (
            ".pipeline/scripts/containerized-build.sh",
            "cargo build --frozen --release\ncargo build --frozen --release\n"
            "bash mssql-odbc/scripts/finalize-artifact.sh release\n",
            True,
        ),
        (
            ".pipeline/scripts/containerized-build.sh",
            "cargo build --frozen --release\n"
            "bash mssql-odbc/scripts/finalize-artifact.sh release\n"
            "cp target/release/mssqlodbc.so /workspace/drop/\n",
            True,
        ),
        (
            ".pipeline/templates/macro-target-good.yml",
            'steps:\n  - script: |\n      cargo rustc --release --target "$(odbcTargetTriple)" -p mssqlodbc --lib --crate-type cdylib\n',
            False,
        ),
        (
            ".pipeline/scripts/valid-lto.sh",
            "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n",
            False,
        ),
        (
            "mssql-odbc/tests/e2e/valid-debug.sh",
            "cargo build --features e2e-test-client-code-page\n"
            "bash mssql-odbc/scripts/finalize-artifact.sh debug\n",
            False,
        ),
        (
            "scripts/other-manifest-with-debug-finalizer.sh",
            "cargo build --release --manifest-path mssql-tds-cli/Cargo.toml\n"
            "bash mssql-odbc/scripts/finalize-artifact.sh debug\n",
            False,
        ),
        (
            "scripts/valid-workspace-check.sh",
            "# cargo build --release -p mssqlodbc\n"
            "cargo build --frozen --release\n",
            False,
        ),
        (
            ".pipeline/scripts/valid-other-crate.sh",
            "cargo rustc -p mssql-sqlcmd --release --lib --crate-type staticlib\n",
            False,
        ),
    ],
)
def test_mssqlodbc_release_lto_static_audit_catches_bypass_mutants(
    tmp_path, rel_path, content, expect_violation
):
    target = tmp_path / rel_path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content, encoding="utf-8", newline="\n")
    scanned, violations = audit_mssqlodbc_release_lto_builds(tmp_path)
    assert scanned == 1
    assert bool(violations) is expect_violation, violations


@pytest.mark.parametrize(
    ("template_yaml", "expect_violation"),
    [
        (
            "steps:\n  - task: PublishPipelineArtifact@1\n    inputs:\n      targetPath: $(Build.SourcesDirectory)/target\n",
            True,
        ),
        (
            "steps:\n  - task: PublishPipelineArtifact@1\n    inputs:\n      targetPath: $(Build.SourcesDirectory)\n",
            True,
        ),
        (
            "steps:\n  - task: PublishPipelineArtifact@1\n    inputs:\n      targetPath: $(Build.SourcesDirectory)/target/release\n",
            True,
        ),
        (
            "steps:\n  - task: CopyFiles@2\n    inputs:\n      SourceFolder: $(Build.SourcesDirectory)/target\n      Contents: '**/*.so'\n",
            True,
        ),
        (
            "steps:\n  - publish: $(Build.SourcesDirectory)/target\n",
            True,
        ),
        (
            "steps:\n  - task: UniversalPackages@0\n    inputs:\n      publishDirectory: $(Build.SourcesDirectory)/target\n",
            True,
        ),
        (
            "steps:\n  - task: CopyFiles@2\n    inputs:\n      Contents: 'target/release/*.so'\n",
            True,
        ),
        (
            "steps:\n  - task: CopyFiles@2\n    inputs:\n      Contents: 'target/release/*.[s]o'\n",
            True,
        ),
        (
            "steps:\n  - task: PublishPipelineArtifact@1\n    inputs:\n      targetPath: $(Pipeline.Workspace)\n",
            True,
        ),
        (
            "steps:\n  - task: PublishPipelineArtifact@1\n    inputs:\n      artifact: default-workspace\n",
            True,
        ),
        (
            "steps:\n  - script: |\n      cp $(Build.SourcesDirectory)/target/release/mssqlodbc.so $(Build.ArtifactStagingDirectory)/\n",
            True,
        ),
        (
            "steps:\n  - task: CopyFiles@2\n    inputs:\n      SourceFolder: $(Build.SourcesDirectory)/target\n      Contents: '**/*.xml'\n",
            False,
        ),
        (
            "steps:\n  - task: PublishPipelineArtifact@1\n    inputs:\n      targetPath: $(Build.SourcesDirectory)/target/cobertura.xml\n",
            False,
        ),
    ],
)
def test_unpublished_workspace_container_publication_audit_rejects_ancestor_paths(
    template_yaml, expect_violation
):
    violations = audit_unpublished_workspace_container_template(yaml.safe_load(template_yaml))
    assert bool(violations) is expect_violation, violations


@pytest.mark.parametrize(
    ("files", "expect_violation"),
    [
        (
            {
                ".pipeline/caller.yml": (
                    "parameters:\n"
                    "  - name: buildCommand\n"
                    "    type: string\n"
                    "    default: cargo build --release -p mssqlodbc\n"
                    "steps:\n"
                    "  - template: templates/callee.yml\n"
                    "    parameters:\n"
                    "      buildCommand: ${{ parameters.buildCommand }}\n"
                ),
                ".pipeline/templates/callee.yml": (
                    "parameters:\n"
                    "  - name: buildCommand\n"
                    "    type: string\n"
                    "    default: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                    "steps:\n"
                    "  - script: ${{ parameters.buildCommand }}\n"
                ),
            },
            True,
        ),
        (
            {
                ".pipeline/caller.yml": (
                    "steps:\n"
                    "  - template: templates/callee.yml\n"
                    "    parameters:\n"
                    "      buildCommand: cargo build --release\n"
                ),
                ".pipeline/templates/callee.yml": (
                    "parameters:\n"
                    "  - name: buildCommand\n"
                    "    type: string\n"
                    "    default: cargo rustc --release --lib --crate-type cdylib\n"
                    "steps:\n"
                    "  - script: ${{ parameters.buildCommand }}\n"
                    "    workingDirectory: mssql-odbc\n"
                ),
            },
            True,
        ),
        (
            {
                ".pipeline/caller.yml": (
                    "steps:\n"
                    "  - template: templates/callee.yml\n"
                    "    parameters:\n"
                    "      buildFlags: --release\n"
                ),
                ".pipeline/templates/callee.yml": (
                    "parameters:\n"
                    "  - name: buildFlags\n"
                    "    type: string\n"
                    "    default: ''\n"
                    "steps:\n"
                    "  - script: cargo build ${{ parameters.buildFlags }} -p mssqlodbc\n"
                ),
            },
            True,
        ),
        (
            {
                ".pipeline/caller.yml": (
                    "steps:\n"
                    "  - template: templates/callee.yml\n"
                    "    parameters:\n"
                    "      crateType: rlib\n"
                ),
                ".pipeline/templates/callee.yml": (
                    "parameters:\n"
                    "  - name: crateType\n"
                    "    type: string\n"
                    "    default: cdylib\n"
                    "steps:\n"
                    "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type ${{ parameters.crateType }}\n"
                ),
            },
            True,
        ),
        (
            {
                ".pipeline/caller.yml": (
                    "steps:\n"
                    "  - template: templates/callee.yml\n"
                    "    parameters:\n"
                    "      buildFlags: --frozen\n"
                ),
                ".pipeline/templates/callee.yml": (
                    "parameters:\n"
                    "  - name: buildFlags\n"
                    "    type: string\n"
                    "    default: --locked\n"
                    "steps:\n"
                    "  - script: cargo ${{ parameters.buildFlags }} build --release -p mssqlodbc\n"
                ),
            },
            True,
        ),
        (
            {
                ".pipeline/caller.yml": (
                    "steps:\n"
                    "  - template: templates/callee.yml\n"
                    "    parameters:\n"
                    "      subcmd: build\n"
                ),
                ".pipeline/templates/callee.yml": (
                    "parameters:\n"
                    "  - name: subcmd\n"
                    "    type: string\n"
                    "    default: check\n"
                    "steps:\n"
                    "  - script: cargo ${{ parameters.subcmd }} --release -p mssqlodbc\n"
                ),
            },
            True,
        ),
        (
            {
                ".pipeline/caller.yml": (
                    "steps:\n"
                    "  - template: templates/callee.yml\n"
                    "    parameters:\n"
                    "      targetTriple: x86_64-unknown-linux-gnu\n"
                ),
                ".pipeline/templates/callee.yml": (
                    "parameters:\n"
                    "  - name: targetTriple\n"
                    "    type: string\n"
                    "    default: x86_64-unknown-linux-gnu\n"
                    "steps:\n"
                    '  - script: cargo rustc --release --target "${{ parameters.targetTriple }}" -p mssqlodbc --lib --crate-type cdylib\n'
                ),
            },
            False,
        ),
        (
            {
                "scripts/caller.sh": (
                    "export CARGO_PROFILE_RELEASE_LTO=off\n"
                    "bash scripts/callee.sh\n"
                ),
                "scripts/callee.sh": (
                    "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            True,
        ),
        (
            {
                "extra-config.toml": "[profile.release]\nlto = false\n",
                "scripts/config-disabled.sh": (
                    "cargo --config ./extra-config.toml rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            True,
        ),
        (
            {
                "extra-config.toml": '[profile.release]\nlto = "fat"\n',
                "scripts/config-full.sh": (
                    "cargo --config ./extra-config.toml rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            False,
        ),
        (
            {
                "extra-config.toml": '[build]\nrustflags = ["-C", "lto=thin"]\n',
                "scripts/config-rustflags.sh": (
                    "cargo rustc --config=./extra-config.toml --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            True,
        ),
        (
            {
                "scripts/config-missing.sh": (
                    "cargo --config ./missing-config.toml rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            True,
        ),
        (
            {
                "cfg.toml": '[profile.release]\nlto = "fat"\n',
                "mssql-odbc/cfg.toml": '[profile.release]\nlto = "thin"\n',
                "scripts/config-candidate-masking.sh": (
                    "cd mssql-odbc && cargo --config cfg.toml rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            True,
        ),
        (
            {
                ".pipeline/caller-vars-only.yml": (
                    "variables:\n"
                    "  CARGO_PROFILE_RELEASE_LTO: 'off'\n"
                    "steps:\n"
                    "  - template: templates/callee.yml\n"
                ),
                ".pipeline/templates/callee.yml": (
                    "steps:\n"
                    "  - script: cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            True,
        ),
        (
            {
                ".cargo/config.toml": "[profile.release]\nlto = false\n",
                "scripts/implicit-config-disabled.sh": (
                    "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            True,
        ),
        (
            {
                ".cargo/config.toml": '[profile.release]\nlto = "fat"\n',
                "scripts/implicit-config-full.sh": (
                    "cargo rustc --release -p mssqlodbc --lib --crate-type cdylib\n"
                ),
            },
            False,
        ),
    ],
)
def test_mssqlodbc_release_lto_audit_blocks_two_file_template_script_overrides(
    tmp_path, files, expect_violation
):
    for rel_path, content in files.items():
        target = tmp_path / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8", newline="\n")
    scanned, violations = audit_mssqlodbc_release_lto_builds(tmp_path)
    expected_scanned = sum(
        1
        for p in files
        if Path(p).suffix.lower() in (".sh", ".ps1", ".yml", ".yaml")
        or (
            Path(p).parent.name == ".cargo"
            and (Path(p).name == "config" or fnmatch.fnmatchcase(Path(p).name, "config*.toml"))
        )
    )
    assert scanned == expected_scanned
    assert bool(violations) is expect_violation, violations
