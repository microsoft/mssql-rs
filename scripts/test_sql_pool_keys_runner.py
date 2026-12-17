# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

import importlib.util
import os
from pathlib import Path
import subprocess
import shutil
import sys
import tomllib
from types import SimpleNamespace

import pytest
import yaml

ROOT = Path(__file__).parents[1]
SPEC = importlib.util.spec_from_file_location(
    "pool_key_runner", ROOT / ".pipeline" / "scripts" / "run-sql-pool-keys.py"
)
assert SPEC and SPEC.loader
runner = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(runner)

RECOVERY_AUTH_SPEC = importlib.util.spec_from_file_location(
    "recovery_auth_runner", ROOT / ".pipeline" / "scripts" / "run_recovery_auth_tests.py"
)
assert RECOVERY_AUTH_SPEC and RECOVERY_AUTH_SPEC.loader
recovery_auth_runner = importlib.util.module_from_spec(RECOVERY_AUTH_SPEC)
RECOVERY_AUTH_SPEC.loader.exec_module(recovery_auth_runner)


@pytest.fixture
def configured_runner(monkeypatch, tmp_path):
    consumer = tmp_path / "consumer" / "mssql_python" / "__init__.py"
    monkeypatch.setitem(sys.modules, "mssql_python", SimpleNamespace(__file__=str(consumer)))
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner.importlib.metadata, "version", lambda _: "1.18.0")
    return tmp_path, consumer


@pytest.mark.parametrize("existing_lock", [False, True])
def test_runner_uses_active_consumer_and_runs_ignored_parser_contract(
    configured_runner, monkeypatch, existing_lock
):
    root, consumer = configured_runner
    manifest = root / "mssql-py-core" / "Cargo.toml"
    lock = manifest.with_name("Cargo.lock")
    if existing_lock:
        lock.parent.mkdir()
        lock.write_text("existing lock", encoding="utf-8")
    calls = []
    monkeypatch.setattr(runner.subprocess, "run", lambda args, **kw: calls.append((args, kw)))
    runner.main()
    assert len(calls) == (2 if existing_lock else 3)
    if not existing_lock:
        assert calls[0][0] == ["cargo", "generate-lockfile", "--manifest-path", str(manifest)]
    assert calls[-2][0] == ["cargo", "fetch", "--locked", "--manifest-path", str(manifest)]
    for _, kwargs in calls:
        assert kwargs["check"] is True
        assert kwargs["cwd"] == root
        assert kwargs["env"]["PYO3_PYTHON"] == sys.executable
    args, kwargs = calls[-1]
    assert args[:3] == ["cargo", "nextest", "run"]
    assert "--config-file" not in args
    assert args[args.index("--run-ignored") + 1] == "all"
    assert args[args.index("--profile") + 1] == "pool-key"
    assert "test(connection_key::)" in args[args.index("-E") + 1]
    assert "not test(emit_process_key_digest)" in args[args.index("-E") + 1]
    assert "--frozen" in args
    assert kwargs["check"] is True
    assert kwargs["cwd"] == root
    assert kwargs["env"]["PYO3_PYTHON"] == sys.executable
    paths = kwargs["env"]["PYTHONPATH"].split(os.pathsep)
    assert paths[0] == str(consumer.resolve().parents[1])
    assert all(entry in paths for entry in sys.path if entry)
    if existing_lock:
        assert lock.read_text(encoding="utf-8") == "existing lock"


def test_runner_llvm_cov_mode_reuses_instrumented_build(configured_runner, monkeypatch):
    root, _ = configured_runner
    (root / "mssql-py-core").mkdir()
    (root / "mssql-py-core" / "Cargo.lock").write_text("", encoding="utf-8")
    calls = []
    monkeypatch.setattr(runner.subprocess, "run", lambda args, **kw: calls.append(args))
    runner.main(["--llvm-cov"])
    assert calls[-1][:4] == ["cargo", "llvm-cov", "nextest", "--no-report"]
    assert calls[-1][calls[-1].index("--profile") + 1] == "pool-key"


def test_runner_parser_only_selects_ignored_parser_contract(configured_runner, monkeypatch):
    calls = []
    monkeypatch.setattr(runner.subprocess, "run", lambda args, **kw: calls.append(args))
    runner.main(["--llvm-cov", "--parser-only"])
    args = calls[-1]
    assert args[args.index("--run-ignored") + 1] == "only"
    assert args[args.index("-E") + 1] == (
        "test(connection_key::tests::python_parser_builds_compatible_keys)"
    )


def test_pool_key_profile_preserves_ci_timeout():
    root_config = tomllib.loads((ROOT / ".config" / "nextest.toml").read_text(encoding="utf-8"))
    pycore_config = tomllib.loads(
        (ROOT / "mssql-py-core" / ".config" / "nextest.toml").read_text(encoding="utf-8")
    )
    assert pycore_config["profile"]["pool-key"]["slow-timeout"] == (
        root_config["profile"]["ci"]["slow-timeout"]
    )


@pytest.mark.parametrize(
    ("existing_lock", "failing_command"),
    [
        (False, "generate-lockfile"),
        (False, "fetch"),
        (False, "nextest"),
        (True, "fetch"),
        (True, "nextest"),
    ],
)
def test_runner_preserves_existing_lock_and_propagates_failure(
    configured_runner, monkeypatch, existing_lock, failing_command
):
    root, _ = configured_runner
    manifest_dir = root / "mssql-py-core"
    lock = manifest_dir / "Cargo.lock"
    if existing_lock:
        manifest_dir.mkdir()
        lock.write_text("existing lock", encoding="utf-8")
    calls = []

    def fail(args, **kwargs):
        calls.append(args)
        if args[1] == failing_command:
            raise subprocess.CalledProcessError(100, args)

    monkeypatch.setattr(runner.subprocess, "run", fail)
    with pytest.raises(subprocess.CalledProcessError) as error:
        runner.main()
    expected = ["fetch", "nextest"] if existing_lock else ["generate-lockfile", "fetch", "nextest"]
    assert [args[1] for args in calls] == expected[: expected.index(failing_command) + 1]
    assert error.value.returncode == 100
    assert error.value.cmd == calls[-1]
    if existing_lock:
        assert lock.read_text(encoding="utf-8") == "existing lock"


@pytest.mark.parametrize("existing_path", [None, "", "existing-python-libs"])
def test_linux_runner_exposes_active_python_shared_library(
    configured_runner, monkeypatch, existing_path
):
    monkeypatch.setattr(runner.sys, "platform", "linux")
    monkeypatch.setattr(
        runner.sysconfig, "get_config_var", lambda name: {"LIBDIR": "python-lib"}[name]
    )
    if existing_path is None:
        monkeypatch.delenv("LD_LIBRARY_PATH", raising=False)
    else:
        monkeypatch.setenv("LD_LIBRARY_PATH", existing_path)
    calls = []
    monkeypatch.setattr(runner.subprocess, "run", lambda args, **kw: calls.append(kw))
    runner.main()
    expected = os.pathsep.join(["python-lib", existing_path]) if existing_path else "python-lib"
    assert all(call["env"]["LD_LIBRARY_PATH"] == expected for call in calls)
    assert os.environ.get("LD_LIBRARY_PATH") == existing_path


@pytest.mark.parametrize("libdir", [None, ""])
def test_linux_runner_rejects_missing_python_library_directory(
    configured_runner, monkeypatch, libdir
):
    monkeypatch.setattr(runner.sys, "platform", "linux")
    monkeypatch.setattr(runner.sysconfig, "get_config_var", lambda _: libdir)
    calls = []
    monkeypatch.setattr(runner.subprocess, "run", lambda args, **kw: calls.append(args))
    with pytest.raises(RuntimeError, match="LIBDIR"):
        runner.main()
    assert calls == []


@pytest.mark.parametrize(
    ("configured_target", "expected"),
    [(None, "10.15"), ("", "10.15"), ("10.15", "10.15"), ("26.0", "26.0"), ("10.12", "10.12")],
)
def test_macos_runner_sets_supported_default_and_preserves_explicit_target(
    configured_runner, monkeypatch, configured_target, expected
):
    monkeypatch.setattr(runner.sys, "platform", "darwin")
    if configured_target is None:
        monkeypatch.delenv("MACOSX_DEPLOYMENT_TARGET", raising=False)
    else:
        monkeypatch.setenv("MACOSX_DEPLOYMENT_TARGET", configured_target)
    calls = []
    monkeypatch.setattr(runner.subprocess, "run", lambda args, **kw: calls.append(kw))
    runner.main()
    assert all(call["env"]["MACOSX_DEPLOYMENT_TARGET"] == expected for call in calls)
    assert os.environ.get("MACOSX_DEPLOYMENT_TARGET") == configured_target


def test_windows_runner_preserves_existing_platform_environment(configured_runner, monkeypatch):
    monkeypatch.setattr(runner.sys, "platform", "win32")
    monkeypatch.setenv("LD_LIBRARY_PATH", "existing-python-libs")
    monkeypatch.setenv("MACOSX_DEPLOYMENT_TARGET", "26.0")
    calls = []
    monkeypatch.setattr(runner.subprocess, "run", lambda args, **kw: calls.append(kw))
    runner.main()
    assert all(call["env"]["LD_LIBRARY_PATH"] == "existing-python-libs" for call in calls)
    assert all(call["env"]["MACOSX_DEPLOYMENT_TARGET"] == "26.0" for call in calls)


def _steps(node):
    if isinstance(node, list):
        for item in node:
            yield from _steps(item)
    elif isinstance(node, dict):
        if any(key in node for key in ("script", "pwsh", "bash", "task")):
            yield node
        for value in node.values():
            yield from _steps(value)


def _template_steps(name):
    path = ROOT / ".pipeline" / "templates" / name
    return list(_steps(yaml.safe_load(path.read_text(encoding="utf-8"))))


def test_key_contracts_run_in_existing_build_jobs_on_pr_and_ci():
    stages = yaml.safe_load(
        (ROOT / ".pipeline" / "templates" / "validation-stages.yml").read_text(encoding="utf-8")
    )["stages"]
    stage = next(item for item in stages if item.get("stage") == "Build_mssql_python")
    assert all(item.get("job") != "Test_SQL_Pool_Keys" for item in stage["jobs"])
    assert any(item.get("job") == "Build_mssql_python_MacOS" for item in stage["jobs"])

    steps = _template_steps("build-template.yml")
    run = next(s for s in steps if "run-sql-pool-keys.py" in str(s.get("script")))
    assert run["script"].startswith("$(POOL_KEY_PYTHON) ")
    assert run["condition"] == "succeeded()"
    installs = [
        s for s in steps if "requirements-pool-key.txt" in str(s.get("pwsh") or s.get("script"))
    ]
    assert len(installs) == 2
    pool = next(s for s in steps if "--profile pool-sql" in str(s.get("script")))
    assert pool["env"]["${{ if eq(parameters.runSqlPoolKeyTests, true) }}"] == {
        "PYO3_PYTHON": "$(POOL_KEY_PYTHON)"
    }

    container = _template_steps("build-template-container.yml")
    ci_run = next(s for s in container if "--pool-key-only" in str(s.get("script")))
    assert "ne(variables['Build.Reason'], 'PullRequest')" in ci_run["condition"]
    script = (ROOT / ".pipeline" / "scripts" / "containerized-pycore-rust-test.sh").read_text(
        encoding="utf-8"
    )
    assert "run-sql-pool-keys.py --llvm-cov --parser-only" in script
    assert script.index("run-sql-pool-keys.py --llvm-cov --parser-only") < script.index(
        "cargo llvm-cov report"
    )

    for publications in (steps, container):
        publication = next(
            s
            for s in publications
            if s.get("task") == "PublishTestResults@2"
            and "pool-key" in s["inputs"]["testResultsFiles"]
        )
        assert "PullRequest" not in publication["condition"]
        assert publication["inputs"]["failTaskOnFailedTests"] is True
        assert publication["inputs"]["failTaskOnMissingResultsFile"] is True

    native_publication = next(
        s
        for s in steps
        if s.get("task") == "PublishTestResults@2"
        and "pool-key" in s["inputs"]["testResultsFiles"]
    )
    assert native_publication["inputs"]["testResultsFiles"] == (
        "$(Build.SourcesDirectory)/mssql-py-core/target/nextest/pool-key/junit.xml"
    )

    requirements = ROOT / "mssql-py-core" / "tests" / "requirements-pool-key.txt"
    assert "mssql-python>=1.18.0" in requirements.read_text(encoding="utf-8").splitlines()

    recovery = ROOT / ".pipeline" / "scripts" / "run_recovery_auth_tests.py"
    recovery_script = recovery.read_text(encoding="utf-8")
    assert "sys.version_info[:2] != (3, 13)" in recovery_script
    assert "maturin" in recovery_script
    assert "mssql-mock-tds-py/Cargo.toml" in recovery_script
    assert "test_async_entra_recovery.py" in recovery_script
    assert 'suite.get("skipped", "0")' in recovery_script

    template = (ROOT / ".pipeline" / "templates" / "build-template.yml").read_text(
        encoding="utf-8"
    )
    assert "runRecoveryAuthTests" in template
    assert "UsePythonVersion@0" in template
    assert "run_recovery_auth_tests.py" in template

    container_template = (
        ROOT / ".pipeline" / "templates" / "build-template-container.yml"
    ).read_text(encoding="utf-8")
    assert "runRecoveryAuthTests" in container_template
    assert "run_recovery_auth_tests.sh" in container_template

    validation = (
        ROOT / ".pipeline" / "templates" / "validation-stages.yml"
    ).read_text(encoding="utf-8")
    assert validation.count("runRecoveryAuthTests: true") == 3


def test_macos_keys_run_in_build_job_without_sql_setup_or_coverage():
    stages = yaml.safe_load(
        (ROOT / ".pipeline" / "templates" / "validation-stages.yml").read_text(encoding="utf-8")
    )["stages"]
    stage = next(item for item in stages if item.get("stage") == "Build")
    jobs = {job.get("job"): job for job in stage["jobs"]}
    # Test_MacOS exists only on the CI path, inside a `${{ if }}` wrapper.
    for entry in stage["jobs"]:
        if "job" in entry:
            continue
        for nested in entry.values():
            if isinstance(nested, list):
                jobs.update({job.get("job"): job for job in nested if isinstance(job, dict)})

    def native_template(job):
        return next(step for step in job["steps"] if step.get("template") == "build-template.yml")

    build = jobs["Build_MacOS"]
    params = native_template(build)["parameters"]
    assert params["runSqlPoolKeyTests"] is True
    assert params["enableTests"] is False
    assert "dependsOn" not in build
    assert all(step.get("template") != "sql-setup-template.yml" for step in build["steps"])
    assert not native_template(jobs["Test_MacOS"])["parameters"].get("runSqlPoolKeyTests")
    assert native_template(jobs["Build_Windows"])["parameters"]["runSqlPoolKeyTests"] is True

    steps = yaml.safe_load(
        (ROOT / ".pipeline" / "templates" / "build-template.yml").read_text(encoding="utf-8")
    )["steps"]
    mac_keys_only = (
        "${{ if and(eq(parameters.osType, 'MacOS'), eq(parameters.enableTests, false), "
        "eq(parameters.runSqlPoolKeyTests, true)) }}"
    )
    key_steps = [
        item
        for step in steps
        for item in step.get("${{ if eq(parameters.runSqlPoolKeyTests, true) }}", [])
    ]
    install, = next(step[mac_keys_only] for step in steps if mac_keys_only in step)
    assert install["script"].endswith(" --nextest-only")
    assert "condition" not in install
    run = next(step for step in key_steps if "run-sql-pool-keys.py" in step.get("script", ""))
    assert not run.get("env")


def _jobs(node):
    if isinstance(node, dict):
        if "job" in node:
            yield node
        for value in node.values():
            yield from _jobs(value)
    elif isinstance(node, list):
        for item in node:
            yield from _jobs(item)


def test_hosted_azure_pipelines_pool_is_reserved_for_macos():
    for path in ("templates/validation-stages.yml", "validation-pipeline-ci.yml"):
        document = yaml.safe_load((ROOT / ".pipeline" / path).read_text(encoding="utf-8"))
        for job in _jobs(document):
            pool = job.get("pool")
            if isinstance(pool, dict) and pool.get("name") == "Azure Pipelines":
                assert str(pool.get("vmImage", "")).startswith("macOS"), (path, job["job"])


def test_runner_suite_is_selected_by_ci():
    stages = yaml.safe_load(
        (ROOT / ".pipeline" / "templates" / "validation-stages.yml").read_text(encoding="utf-8")
    )["stages"]
    stage = next(item for item in stages if item.get("stage") == "Build")
    job = next(item for item in stage["jobs"] if item.get("job") == "Build_Windows")
    step = next(
        item for item in job["steps"] if "python -m pytest scripts/" in item.get("pwsh", "")
    )
    command = next(line for line in step["pwsh"].splitlines() if "python -m pytest" in line)
    assert "scripts/test_sql_pool_keys_runner.py" in command.split()
    assert "-k" not in command.split()
    assert "continueOnError" not in step


def test_recovery_auth_contracts_run_in_existing_platform_jobs():
    validation = (ROOT / ".pipeline" / "templates" / "validation-stages.yml").read_text(
        encoding="utf-8"
    )
    assert validation.count("runRecoveryAuthTests: true") == 3

    for name in ("build-template.yml", "build-template-container.yml"):
        steps = _template_steps(name)
        python_version_tasks = [
            step
            for step in steps
            if step.get("task") == "UsePythonVersion@0"
        ]
        if name == "build-template-container.yml":
            assert not python_version_tasks
        else:
            assert any(
                step["inputs"]["versionSpec"] == "3.13" and step["inputs"]["addToPath"] is True
                for step in python_version_tasks
            )
        assert any("run_recovery_auth_tests" in str(step) for step in steps)
        publication = next(
            step
            for step in steps
            if step.get("task") == "PublishTestResults@2"
            and "recovery-auth-junit.xml" in step["inputs"]["testResultsFiles"]
        )
        assert publication["condition"] == "succeededOrFailed()"
        assert publication["inputs"]["failTaskOnFailedTests"] is True
        assert publication["inputs"]["failTaskOnMissingResultsFile"] is True


@pytest.mark.parametrize(
    ("report", "succeeds"),
    [
        ('<testsuites><testsuite tests="204" skipped="0"/></testsuites>', True),
        ('<testsuites><testsuite tests="204" skipped="1"/></testsuites>', False),
        ('<testsuites><testsuite tests="0" skipped="0"/></testsuites>', False),
        ('<testsuites/>', False),
    ],
)
def test_auth_contract_ci_rejects_skipped_or_empty_execution(tmp_path, report, succeeds):
    junit = tmp_path / "auth.xml"
    junit.write_text(report, encoding="utf-8")
    if succeeds:
        recovery_auth_runner.validate_junit(junit)
    else:
        with pytest.raises(RuntimeError):
            recovery_auth_runner.validate_junit(junit)


@pytest.mark.parametrize("with_lifecycle", [False, True])
def test_recovery_runner_reuses_its_installed_wheel_for_lifecycle(
    tmp_path, monkeypatch, with_lifecycle
):
    recovery = recovery_auth_runner
    marker = str(tmp_path)
    monkeypatch.setattr(recovery, "ROOT", tmp_path)
    monkeypatch.setattr(recovery.sys, "version_info", (3, 13))
    monkeypatch.setenv("OPENSSL_DIR", marker)
    monkeypatch.setattr(recovery.subprocess, "check_output", lambda *args, **kwargs: marker)
    monkeypatch.delenv("SQL_PASSWORD", raising=False)
    monkeypatch.delenv("RUN_PLATFORM_LIFECYCLE_TESTS", raising=False)
    monkeypatch.delenv("LIFECYCLE_SQL_PASSWORD", raising=False)
    if with_lifecycle:
        monkeypatch.setenv("RUN_PLATFORM_LIFECYCLE_TESTS", "true")
        monkeypatch.setenv("LIFECYCLE_SQL_PASSWORD", marker)

    def create_venv(builder, directory):
        assert "LIFECYCLE_SQL_PASSWORD" not in os.environ

    calls = []

    def run(command, *, cwd, env, check):
        assert check is True
        assert "LIFECYCLE_SQL_PASSWORD" not in (os.environ if env is None else env)
        calls.append((command, cwd, env))
        if command[1:4] == ["-m", "maturin", "build"]:
            output = Path(command[command.index("--out") + 1])
            manifest = command[command.index("--manifest-path") + 1]
            (output / f"{Path(manifest).parent.name}.whl").touch()
        if command[1:3] == ["-m", "pytest"]:
            assert "SQL_PASSWORD" not in env
            report = next(arg.split("=", 1)[1] for arg in command if arg.startswith("--junitxml="))
            Path(report).write_text('<testsuite tests="1" skipped="0"/>', encoding="utf-8")

    monkeypatch.setattr(recovery.venv.EnvBuilder, "create", create_venv)
    monkeypatch.setattr(recovery.subprocess, "run", run)
    recovery.main()

    builds = [command for command, _, _ in calls if command[1:4] == ["-m", "maturin", "build"]]
    assert len(builds) == 2
    install_index = next(i for i, (command, _, _) in enumerate(calls) if "--no-deps" in command)
    recovery_command, _, _ = calls[install_index + 1]
    assert recovery_command[1:3] == ["-m", "pytest"]
    assert len(calls) == install_index + (3 if with_lifecycle else 2)
    if with_lifecycle:
        command, cwd, env = calls[-1]
        assert command == [recovery_command[0], "tests/run_platform_lifecycle_tests.py"]
        assert cwd == tmp_path / "mssql-py-core"
        assert env["SQL_SERVER"] == "localhost,1433"
        assert env["SQL_PASSWORD"] == marker


def test_recovery_runner_does_not_skip_live_lifecycle_when_password_is_missing(monkeypatch):
    monkeypatch.setattr(recovery_auth_runner.sys, "version_info", (3, 13))
    monkeypatch.setenv("RUN_PLATFORM_LIFECYCLE_TESTS", "true")
    monkeypatch.delenv("LIFECYCLE_SQL_PASSWORD", raising=False)

    with pytest.raises(RuntimeError, match="requires LIFECYCLE_SQL_PASSWORD"):
        recovery_auth_runner.main()
