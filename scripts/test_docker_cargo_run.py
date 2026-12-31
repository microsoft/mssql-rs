# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Docker wrapper contracts; no Docker daemon, registry, or feed access needed."""

import os
import re
import shlex
import shutil
import subprocess
import sys
import uuid
import venv
from pathlib import Path

import pytest
import yaml

_ROOT = Path(__file__).parents[1]
_TEMPLATES = _ROOT / ".pipeline" / "templates"
_BASH = shutil.which("bash")
_REGISTRIES = ("MSSQL_RS_PUBLIC", "MSSQL_RS")
_TOKENS = tuple(f"CARGO_REGISTRIES_{name}_TOKEN" for name in _REGISTRIES)
_PROVIDERS = tuple(f"CARGO_REGISTRIES_{name}_CREDENTIAL_PROVIDER" for name in _REGISTRIES)
_NON_PR_ENV = "${{ if ne(variables['Build.Reason'], 'PullRequest') }}"
_ARGS = ("--rm", "-v", "workspace with spaces:/workspace", "test-image", "cargo", "check")
_SLES_IMAGE = "registry.suse.com/suse/sle15"
# Every container keeps Cargo's automatic cleanup off the registry mounted from the host.
_NO_CACHE_CLEANUP = ("-e", "CARGO_CACHE_AUTO_CLEAN_FREQUENCY=never")


@pytest.fixture
def run_wrapper(tmp_path):
    if _BASH is None:
        if os.name == "nt":
            pytest.skip("Bash execution is enforced by the Linux pipeline job")
        pytest.fail("Bash is required for the Cargo credential regression tests")
    wrapper = Path(".pipeline") / "scripts" / "docker-cargo-run.sh"
    (tmp_path / wrapper.parent).mkdir(parents=True)
    shutil.copyfile(_ROOT / wrapper, tmp_path / wrapper)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "docker").write_text(
        """#!/bin/bash
set -euo pipefail
for registry in MSSQL_RS_PUBLIC MSSQL_RS; do
  for suffix in TOKEN CREDENTIAL_PROVIDER; do
    name="CARGO_REGISTRIES_${registry}_${suffix}"
    if [[ -v "$name" ]]; then
      printf '%s\\0' "$1" "$name" "${!name}" >> docker-env
    fi
  done
done
printf '%s\\n' "$1" >> docker-events
case "$1" in
  info) printf '/mock-docker-root\\n' ;;
  image)
    case "$2" in
      prune) printf '%s\\n' "$*" >> image-events; rm -f cached-image ;;
      inspect) test -f cached-image && test "$(cat cached-image)" = "$3" ;;
      *) exit 99 ;;
    esac
    ;;
  pull)
    attempt=$(grep -cx pull docker-events)
    if (( attempt <= ${PULL_FAILURES:-0} )); then
      exit "$PULL_STATUS"
    fi
    printf '%s\\n' "$2" > cached-image
    ;;
  run)
    printf '%s\\0' "$@" > docker-args
    if [[ -n "${DOCKER_TEST_EXPECT_IMAGE:-}" ]]; then
      test -f cached-image && test "$(cat cached-image)" = "$DOCKER_TEST_EXPECT_IMAGE" || exit 98
    fi
    exit "${DOCKER_RUN_EXIT:-0}"
    ;;
  *) echo "Unexpected Docker invocation" >&2; exit 99 ;;
esac
""",
        encoding="utf-8",
        newline="\n",
    )
    (bin_dir / "df").write_text(
        "#!/bin/bash\nprintf 'Filesystem Blocks Used Available Use%% Mounted\\n'\n"
        "printf 'mock 100 10 90 %s%% /\\n' \"${DISK_USED:-10}\"\n",
        encoding="utf-8",
        newline="\n",
    )
    (bin_dir / "timeout").write_text(
        '#!/bin/bash\nprintf "%s\\n" "$*" >> image-events\nshift 2\nexec "$@"\n',
        encoding="utf-8",
        newline="\n",
    )
    (bin_dir / "sleep").write_text(
        '#!/bin/bash\nprintf "sleep %s\\n" "$*" >> image-events\n',
        encoding="utf-8",
        newline="\n",
    )

    def run(values, script="bash .pipeline/scripts/docker-cargo-run.sh " + shlex.join(_ARGS),
            *, expect_run=True):
        test_inputs = (
            "BUILD_REASON", "DOCKER_RUN_EXIT", "DOCKER_CARGO_DISTRO_TEST_IMAGE",
            "DOCKER_TEST_EXPECT_IMAGE", "DISK_USED", "PULL_FAILURES", "PULL_STATUS",
        )
        env = {
            key: value for key, value in os.environ.items()
            if not key.startswith("CARGO_") and key not in test_inputs
        }
        for path in ("docker-args", "docker-env", "docker-events", "image-events"):
            (tmp_path / path).unlink(missing_ok=True)
        # Export inside Bash so WSL receives the same inputs as Git Bash/Linux.
        setup = "unset " + " ".join((*_TOKENS, *_PROVIDERS, *test_inputs)) + "; "
        setup += "".join(
            f"export {name}={shlex.quote(value)}; " for name, value in values.items()
        )
        # Keep quoting out of the Windows WSL launcher's command-line parser.
        (tmp_path / "invoke.sh").write_text(
            setup + 'chmod +x bin/*; export PATH="$PWD/bin:$PATH"; '
            + script + "\n",
            encoding="utf-8",
            newline="\n",
        )
        result = subprocess.run(
            [_BASH, "-c", "bash ./invoke.sh"],
            cwd=tmp_path,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        run_args = tmp_path / "docker-args"
        assert run_args.exists() == expect_run, result.stdout + result.stderr
        args = run_args.read_bytes().decode().split("\0")[:-1] if expect_run else []
        environment = tmp_path / "docker-env"
        captured_env = environment.read_bytes().decode() if environment.exists() else ""
        assert "CARGO_REGISTRIES_" not in result.stdout + result.stderr
        assert "Token Status" not in result.stdout + result.stderr
        for token in _TOKENS:
            if values.get(token):
                assert values[token] not in result.stdout + result.stderr
        return result, args, captured_env

    return run


@pytest.mark.parametrize("reason", [None, "PullRequest", "IndividualCI", "Manual"])
@pytest.mark.parametrize("state", ["absent", "empty", "unresolved"])
def test_missing_tokens_are_optional_under_nounset(run_wrapper, reason, state):
    values = {} if reason is None else {"BUILD_REASON": reason}
    if state != "absent":
        values.update({name: "" if state == "empty" else f"$({name})" for name in _TOKENS})
    result, args, environment = run_wrapper(values)
    assert result.returncode == 0, result.stderr
    assert args == ["run", *_NO_CACHE_CLEANUP, *_ARGS]
    assert environment == ""


def test_pr_discards_populated_tokens_and_providers(run_wrapper):
    values = {"BUILD_REASON": "PullRequest"}
    values.update({name: uuid.uuid4().hex for name in (*_TOKENS, *_PROVIDERS)})
    result, args, environment = run_wrapper(values)
    assert result.returncode == 0, result.stderr
    assert args == ["run", *_NO_CACHE_CLEANUP, *_ARGS]
    assert environment == ""


@pytest.mark.parametrize("reason", [None, "IndividualCI", "BatchedCI", "Schedule", "Manual"])
@pytest.mark.parametrize("populated", [(0,), (1,), (0, 1)])
def test_non_pr_forwards_each_available_feed(run_wrapper, reason, populated):
    values = {} if reason is None else {"BUILD_REASON": reason}
    expected = ["run"]
    for index in populated:
        # Generated test data includes shell metacharacters to check argument boundaries.
        values[_TOKENS[index]] = uuid.uuid4().hex + " '\" $() ; &"
        expected.extend(("-e", _TOKENS[index], "-e", f"{_PROVIDERS[index]}=cargo:token"))
    result, args, environment = run_wrapper(values)
    assert result.returncode == 0, result.stderr
    assert args == [*expected, *_NO_CACHE_CLEANUP, *_ARGS]
    for index, name in enumerate(_TOKENS):
        if index in populated:
            assert f"run\0{name}\0{values[name]}\0" in environment
            assert values[name] not in args
        else:
            assert name not in environment


@pytest.mark.parametrize("missing", [0, 1])
def test_unresolved_feed_does_not_disable_other_feed(run_wrapper, missing):
    populated = 1 - missing
    values = {
        "BUILD_REASON": "IndividualCI",
        _TOKENS[missing]: f"$({_TOKENS[missing]})",
        _PROVIDERS[missing]: "cargo:token",
        _TOKENS[populated]: uuid.uuid4().hex,
    }
    result, args, environment = run_wrapper(values)
    assert result.returncode == 0, result.stderr
    assert args == [
        "run", "-e", _TOKENS[populated], "-e",
        f"{_PROVIDERS[populated]}=cargo:token", *_NO_CACHE_CLEANUP, *_ARGS,
    ]
    assert _TOKENS[missing] not in environment
    assert _PROVIDERS[missing] not in environment


def test_docker_failure_is_preserved(run_wrapper):
    result, _, _ = run_wrapper({"BUILD_REASON": "PullRequest", "DOCKER_RUN_EXIT": "37"})
    assert result.returncode == 37


@pytest.mark.parametrize(
    "image,cached,used,failures,run_status,inspects,pulls,status",
    [
        (_SLES_IMAGE, True, 10, 0, 0, 1, 0, 0),
        (_SLES_IMAGE, True, 82, 1, 0, 1, 2, 0),
        (_SLES_IMAGE, False, 10, 3, 0, 1, 3, 124),
        (f"{_SLES_IMAGE}:latest", False, 10, 0, 37, 1, 1, 37),
        ("mcr.microsoft.com/azurelinux/base/core:3.0", False, 10, 0, 0, 0, 0, 0),
    ],
)
def test_sles_pull_only_retries_setup(
    run_wrapper, tmp_path, image, cached, used, failures, run_status, inspects, pulls, status,
):
    if cached:
        (tmp_path / "cached-image").write_text(image + "\n", newline="\n")
    values = {
        "DOCKER_CARGO_DISTRO_TEST_IMAGE": image,
        "DOCKER_TEST_EXPECT_IMAGE": image if inspects else "",
        "DISK_USED": str(used),
        "PULL_FAILURES": str(failures),
        "PULL_STATUS": "124",
        "DOCKER_RUN_EXIT": str(run_status),
    }
    command = 'bash .pipeline/scripts/docker-cargo-run.sh --rm "$DOCKER_CARGO_DISTRO_TEST_IMAGE" sles.sh'
    result, args, _ = run_wrapper(values, command, expect_run=status != 124)
    assert result.returncode == status, result.stdout + result.stderr
    events = tmp_path / "image-events"
    expected = ["image prune -af"] * (2 if used == 82 else 0)
    expected += [f"--kill-after=5s 10s docker image inspect {image}"] * inspects
    for i in range(pulls):
        expected.append(f"--kill-after=5s 120s docker pull {image}")
        if i < pulls - 1:
            expected.append("sleep 5")
    assert (events.read_text().splitlines() if events.exists() else []) == expected
    calls = (tmp_path / "docker-events").read_text().splitlines()
    assert calls.count("run") == (status != 124)
    if status == 124:
        assert f"Could not pull {image} after 3 attempts (exit 124)." in result.stderr
    else:
        assert args == ["run", *_NO_CACHE_CLEANUP, "--rm", image, "sles.sh"]


def test_every_pipeline_registry_mount_disables_cache_cleanup():
    launch = re.compile(r"docker-cargo-run\.sh|\bdocker\s+run\b")
    checked = []
    for path in sorted((_ROOT / ".pipeline").rglob("*")):
        if path.suffix not in (".yml", ".yaml", ".sh", ".ps1"):
            continue
        text = path.read_text(encoding="utf-8")
        for match in launch.finditer(text):
            lines = text[match.start():].splitlines()
            command_lines = []
            for command_line in lines:
                command_lines.append(command_line)
                if not command_line.rstrip().endswith("\\"):
                    break
            command = "\n".join(command_lines)
            if ".cargo/registry:" not in command:
                continue
            line = text.count("\n", 0, match.start()) + 1
            checked.append(f"{path.relative_to(_ROOT)}:{line}")
            assert (
                match.group() == "docker-cargo-run.sh"
                or "CARGO_CACHE_AUTO_CLEAN_FREQUENCY=never" in command
            ), f"{checked[-1]} mounts the host Cargo registry without disabling cache cleanup"
    assert any("test-longhaul-template.yml" in location for location in checked)


def load_template(name):
    return yaml.safe_load((_TEMPLATES / name).read_text(encoding="utf-8"))


def wrapper_steps(value):
    if isinstance(value, dict):
        if "docker-cargo-run.sh" in value.get("script", value.get("bash", "")):
            yield value
        for child in value.values():
            yield from wrapper_steps(child)
    elif isinstance(value, list):
        for child in value:
            yield from wrapper_steps(child)


@pytest.mark.parametrize("mode", [None, "shared", "per-job"])
def test_validation_distro_templates_use_the_same_sles_image_for_pull_and_run(mode):
    stages = load_template("validation-stages.yml")["stages"]
    stage = next(item for item in stages if item.get("stage") == ("Test_arm64" if mode else "Test_amd64"))
    jobs = stage["jobs"]
    template = "test-matrix-template.yml"
    if mode:
        selector = "${{ if eq(parameters.sqlInstanceMode, '" + mode + "') }}"
        jobs = next(group[selector] for group in jobs if selector in group)
        template = "test-matrix-template-arm64.yml"
    params = next(job["parameters"] for job in jobs if job.get("template") == template)
    sles = params["matrix"]["SLES15"] if not mode else next(
        target for target in params["targets"] if target["name"] == "SLES15"
    )
    template_jobs = load_template(template)["jobs"]
    if mode:
        assert params["sqlInstanceMode"] == mode
        template_jobs = next(group[selector] for group in template_jobs if selector in group)
    if mode == "shared":
        matrix = next(job["strategy"]["matrix"] for job in template_jobs if job.get("job") == "Test_Matrix_arm64")
        target = matrix["${{ each target in parameters.targets }}"]["${{ target.name }}"]
        assert (target["container"], target["entry"]) == ("${{ target.container }}", "${{ target.entry }}")
    image = "${{ target.container }}" if mode == "per-job" else "$(container)"
    entry = "${{ target.entry }}" if mode == "per-job" else "$(entry)"
    assert (sles["container"], sles["entry"]) == (_SLES_IMAGE, "sles.sh")
    steps = list(wrapper_steps(template_jobs))
    assert len(steps) == 1
    step = steps[0]
    assert step["env"]["DOCKER_CARGO_DISTRO_TEST_IMAGE"] == image
    assert step["script"].splitlines()[-1 if mode else -2].strip().endswith(
        f'"$DOCKER_CARGO_DISTRO_TEST_IMAGE" /workspace/scripts/dockerentry/{entry}'
    )


@pytest.mark.parametrize(
    ("name", "command"),
    [
        ("Run Clippy", "containerized-clippy.sh"),
        ("Run Rust unit tests (mssql-py-core)", "containerized-pycore-rust-test.sh"),
        ("Run SQL-auth pool-key contracts (mssql-py-core)", "containerized-pycore-rust-test.sh --pool-key-only"),
        ("Test Python bindings (mssql-py-core)", "containerized-python-test.sh --coverage"),
        ("Build extensions and verify Python recovery authentication", "bash -c"),
    ],
)
def test_linux_python_builds_select_the_managed_runtime(run_wrapper, name, command):
    template = load_template("build-template-container.yml")
    step = next(step for step in wrapper_steps(template) if step["displayName"] == name)
    result, args, _ = run_wrapper(
        {}, step["script"].replace("${{ parameters.additionalPythonTestArgs }}", "--coverage")
    )
    assert result.returncode == 0, result.stderr
    launcher = "/workspace/.pipeline/scripts/run-with-ci-python.sh"
    expected = shlex.split(command)
    if expected[0] == "bash":
        expected.append("source ~/.cargo/env && exec python3 /workspace/.pipeline/scripts/run_recovery_auth_tests.py")
    else:
        expected[0] = "/workspace/.pipeline/scripts/" + expected[0]
    assert args[-len(expected) - 2:] == ["bash", launcher, *expected]


def test_longhaul_uses_ci_python_for_both_suites(run_wrapper, tmp_path):
    template = load_template("test-longhaul-template.yml")
    step = next(step for step in template["steps"] if step.get("displayName") == "Run Long-Haul BCP Test")
    gate = "${{ if eq(parameters.includeInfraStages, true) }}"
    stages = load_template("validation-stages.yml")["stages"]
    stage = next(item for group in stages for item in group.get(gate, []) if item.get("stage") == "LongHaul")
    callers = [
        entry["parameters"] for job in stage["jobs"] for entry in job["steps"]
        if entry.get("template") == "test-longhaul-template.yml"
    ]
    assert sorted(params["testSelector"] for params in callers) == [
        '-m "longhaul" -k "arrow"', '-m "longhaul" -k "not arrow"'
    ]

    for params in callers:
        script = step["script"].replace("$(SQL_PASSWORD)", "")
        for name, value in params.items():
            script = script.replace("${{ parameters." + name + " }}", str(value))
        result, args, _ = run_wrapper({}, script)
        assert result.returncode == 0, result.stderr
        assert args[-5:-1] == [
            "bash", "/workspace/.pipeline/scripts/run-with-ci-python.sh", "bash", "-c"
        ]
        assert (
            f'pytest tests/ -v {params["testSelector"]} --ignore=tests/mssql_python '
            f'--junitxml={params["resultsFile"]}'
        ) in args[-1]

    for file, body in {
        "bin/update-ca-certificates": "exit 0",
        "bin/python3": 'printf "%s\\0" "$@" > "$HOME/venv-args"; exit 73',
        "system/python3": "exit 74",
        "home/.cargo/env": "",
    }.items():
        path = tmp_path / file
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/bash\n" + body + "\n", encoding="utf-8", newline="\n")
    (tmp_path / "mssql-py-core").mkdir()
    (tmp_path / "longhaul.sh").write_text(
        'chmod +x bin/* system/python3; export HOME="$PWD/home" PATH="$PWD/bin:$PWD/system:$PATH"\n'
        + args[-1].replace("/usr/local/bin", "$PWD/system").replace("/workspace", "$PWD"),
        encoding="utf-8",
        newline="\n",
    )
    result = subprocess.run(
        [_BASH, "-c", "bash ./longhaul.sh"], cwd=tmp_path, capture_output=True, text=True, timeout=30
    )
    assert result.returncode == 73, result.stdout + result.stderr
    assert (tmp_path / "home" / "venv-args").read_bytes() == b"-m\0venv\0/tmp/longhaul-venv\0"


@pytest.mark.parametrize("install_exit", [0, 7])
def test_ci_python_selects_the_managed_interpreter_before_running_the_consumer(tmp_path, install_exit):
    if _BASH is None:
        if os.name == "nt":
            pytest.skip("Bash execution is enforced by the Linux pipeline job")
        pytest.fail("Bash is required for the containerized Python test regression tests")
    launcher = (_ROOT / ".pipeline" / "scripts" / "run-with-ci-python.sh").read_text(encoding="utf-8")
    scripts = {
        "run.sh": launcher.replace("/usr/bin/python3", '"$PWD/bin/python3"'),
        "bin/python3": (
            '[[ "$*" == "-m venv $3" ]] || exit 98\n'
            'mkdir -p "$3/bin"; cp bin/bootstrap "$3/bin/python"; cp bin/uv "$3/bin/uv"'
        ),
        "bin/bootstrap": '[[ "$*" == "-m pip --disable-pip-version-check --quiet install uv=="* ]]',
        "bin/uv": f"""case "$*" in
  '--no-config python install --no-bin 3.11') exit {install_exit} ;;
  '--no-config python find --managed-python 3.11') printf '%s\\n' "$PWD/managed python/bin/python3" ;;
  *) exit 99 ;;
esac
""",
        "managed python/bin/python3": """printf '%s\\0' "$LD_LIBRARY_PATH" "$@" > consumer-args""",
    }
    for name, script in scripts.items():
        path = tmp_path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/bash\n" + script + "\n", encoding="utf-8", newline="\n")
    (tmp_path / "invoke.sh").write_text(
        'chmod +x bin/* "managed python/bin/python3"; mkdir tmp; export TMPDIR="$PWD/tmp"; '
        'export PATH="$PWD/bin:$PATH" LD_LIBRARY_PATH=/existing/lib; '
        'bash run.sh python3 "one argument"\n',
        encoding="utf-8",
        newline="\n",
    )
    result = subprocess.run(
        [_BASH, "-c", "bash ./invoke.sh"], cwd=tmp_path, capture_output=True, text=True, timeout=30
    )
    assert result.returncode == install_exit, result.stdout + result.stderr
    args = tmp_path / "consumer-args"
    if install_exit:
        assert not args.exists()
    else:
        library_path, argument, trailing = args.read_bytes().split(b"\0")
        assert library_path.endswith(b"/managed python/lib:/existing/lib")
        assert argument == b"one argument"
        assert trailing == b""


@pytest.mark.skipif(os.name == "nt", reason="The Python test runner uses a POSIX virtual environment")
@pytest.mark.parametrize("version", [(3, 10), (3, 11)])
def test_python_test_runner_checks_python_before_creating_venv(tmp_path, version):
    script = tmp_path / "test-python.sh"
    script.write_bytes((_ROOT / "dev" / "test-python.sh").read_bytes())
    interpreter = tmp_path / "python3"
    execute_with_version = f"import sys; sys.version_info = {version!r}; exec(sys.argv[1])"
    interpreter.write_text(
        "#!/bin/bash\n"
        'if [[ "$1 $2" == "-m venv" ]]; then\n'
        '    printf "%s\\0" "$@" > "$PYCORE_TEST_VENV_DIR.args"\n'
        '    mkdir "$3"\n'
        '    exit 73\n'
        "fi\n"
        f'exec {shlex.quote(sys.executable)} -I -c {shlex.quote(execute_with_version)} "$3"\n',
        encoding="utf-8",
    )
    interpreter.chmod(0o755)
    env_dir = tmp_path / "new venv"
    env = {**os.environ, "PYCORE_TEST_VENV_DIR": str(env_dir), "PATH": f"{tmp_path}:{os.environ['PATH']}"}
    result = subprocess.run([_BASH, str(script), "--skip-integration"], env=env,
                            capture_output=True, text=True, timeout=30)
    calls = env_dir.with_suffix(".args")
    if version == (3, 10):
        assert result.returncode == 1, result.stdout + result.stderr
        assert "Python 3.11+ is required on PATH" in result.stderr
        assert not env_dir.exists()
        assert not calls.exists()
    else:
        assert result.returncode == 73, result.stdout + result.stderr
        assert env_dir.is_dir()
        assert calls.read_bytes().split(b"\0") == [b"-m", b"venv", os.fsencode(env_dir), b""]


@pytest.mark.skipif(os.name == "nt", reason="The Python test runner uses a POSIX virtual environment")
@pytest.mark.parametrize("with_pip", [False, True])
def test_python_test_runner_checks_reused_venv(tmp_path, with_pip):
    script = tmp_path / "dev" / "test-python.sh"
    script.parent.mkdir()
    script.write_bytes((_ROOT / "dev" / "test-python.sh").read_bytes())
    certs = tmp_path / "tests" / "test_certificates"
    certs.mkdir(parents=True)
    for name in ("valid_cert.pem", "key.pem"):
        (certs / name).touch()
    env_dir = tmp_path / "existing venv"
    venv.create(env_dir)
    (env_dir / "keep").touch()
    calls = tmp_path / "calls"
    if with_pip:
        # Provide an importable pip module but no pip launcher, as with inherited site packages.
        purelib = subprocess.check_output(
            [env_dir / "bin" / "python", "-I", "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"],
            text=True,
        ).strip()
        package = Path(purelib) / "pip"
        package.mkdir()
        (package / "__init__.py").touch()
        (package / "__main__.py").write_text(
            "import os, sys\n"
            "from pathlib import Path\n"
            "Path(sys.prefix).parent.joinpath('calls').write_bytes(b'\\0'.join(map(os.fsencode, sys.argv[1:])) + b'\\0')\n"
            "sys.exit(73)\n",
            encoding="utf-8",
        )
    pip = tmp_path / "pip"
    pip.write_text("#!/bin/bash\nexit 74\n", encoding="utf-8")
    pip.chmod(0o755)
    env = {**os.environ, "PYCORE_TEST_VENV_DIR": str(env_dir), "PATH": f"{tmp_path}:{os.environ['PATH']}"}
    supported = with_pip and sys.version_info >= (3, 11)

    for _ in range(2):
        result = subprocess.run(
            [_BASH, str(script), "--skip-integration"],
            env=env, capture_output=True, text=True, timeout=30,
        )
        assert (env_dir / "keep").is_file()
        if supported:
            assert result.returncode == 73, result.stdout + result.stderr
            assert calls.read_bytes() == b"install\0--upgrade\0pip\0-q\0"
            calls.unlink()
        else:
            assert result.returncode == 1, result.stdout + result.stderr
            assert "requires Python 3.11+ with pip" in result.stderr
            assert str(env_dir) in result.stderr
            assert not calls.exists()


def test_linux_python_recovery_uses_the_full_pr_run_or_the_focused_non_pr_run(run_wrapper):
    gate = "${{ if eq(parameters.runRecoveryAuthTests, true) }}"
    steps = load_template("build-template-container.yml")["steps"]
    recovery, publish = next(step[gate] for step in steps if gate in step)
    full = next(step for step in steps if step.get("displayName") == "Test Python bindings (mssql-py-core)")
    assert recovery["condition"] == "and(succeeded(), ne(variables['Build.Reason'], 'PullRequest'))"
    assert publish["condition"] == "and(succeededOrFailed(), ne(variables['Build.Reason'], 'PullRequest'))"
    assert full["condition"] == "and(succeeded(), eq(variables['Build.Reason'], 'PullRequest'))"
    assert full["env"][gate] == {"REQUIRE_PYTHON_RECOVERY_AUTH": "true"}

    result, args, _ = run_wrapper({"BUILD_REASON": "IndividualCI"}, recovery["script"])
    assert result.returncode == 0, result.stderr
    mounts = [args[index + 1] for index, arg in enumerate(args) if arg == "-v"]
    assert [mount.rsplit(":", 1)[-1] for mount in mounts] == [
        "/workspace", "/root/.cargo/registry", "/root/.cargo/git"
    ]
    result, args, _ = run_wrapper(
        {"BUILD_REASON": "PullRequest"},
        full["script"].replace("${{ parameters.additionalPythonTestArgs }}", "--coverage"),
    )
    assert result.returncode == 0, result.stderr
    assert "REQUIRE_PYTHON_RECOVERY_AUTH" in [
        args[index + 1] for index, arg in enumerate(args) if arg == "-e"
    ]
    assert args[-2:] == ["/workspace/.pipeline/scripts/containerized-python-test.sh", "--coverage"]


@pytest.mark.parametrize(
    ("require", "verifier_exit", "expected_exit", "verified"),
    [("true", 0, 0, True), ("true", 7, 7, True), (None, 0, 0, False)],
)
def test_containerized_python_test_verifies_the_full_suite_report_only_when_required(
    tmp_path, require, verifier_exit, expected_exit, verified
):
    if _BASH is None:
        if os.name == "nt":
            pytest.skip("Bash execution is enforced by the Linux pipeline job")
        pytest.fail("Bash is required for the containerized Python test regression tests")
    script = (_ROOT / ".pipeline" / "scripts" / "containerized-python-test.sh").read_text(encoding="utf-8")
    assert script.count("/workspace") == 2
    script = script.replace("/workspace", ".")
    (tmp_path / "run.sh").write_text(script, encoding="utf-8", newline="\n")
    stubs = {
        "bin/update-ca-certificates": "",
        "bin/python3": f'printf "%s\\0" "$@" > verifier-args\nexit {verifier_exit}',
        "home/.cargo/env": "",
        ".pipeline/scripts/ensure-rust-toolchain.sh": "",
        "dev/test-python.sh": (
            'printf "%s\\0" "$PYCORE_TEST_VENV_DIR" "$@" > suite-args\n[[ ! -e verifier-args ]]'
        ),
    }
    for name, body in stubs.items():
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_text("#!/bin/bash\n" + body + "\n", encoding="utf-8", newline="\n")
    setup = "unset REQUIRE_PYTHON_RECOVERY_AUTH; "
    if require is not None:
        setup += f"export REQUIRE_PYTHON_RECOVERY_AUTH={require}; "
    (tmp_path / "invoke.sh").write_text(
        setup + 'chmod +x bin/* dev/test-python.sh; export HOME="$PWD/home" PATH="$PWD/bin:$PATH"; '
        "bash ./run.sh --coverage\n",
        encoding="utf-8",
        newline="\n",
    )
    result = subprocess.run(
        [_BASH, "-c", "bash ./invoke.sh"], cwd=tmp_path, capture_output=True, text=True, timeout=30
    )
    assert result.returncode == expected_exit, result.stdout + result.stderr
    assert (tmp_path / "suite-args").read_bytes().split(b"\0")[:-1] == [
        b"/tmp/pycore-python-venv", b"--coverage"
    ]
    verifier = tmp_path / "verifier-args"
    assert verifier.exists() == verified
    if verified:
        assert verifier.read_bytes().split(b"\0")[:-1] == [
            b".pipeline/scripts/run_recovery_auth_tests.py",
            b"--verify-report",
            b"mssql-py-core/pytest-results.xml",
        ]


@pytest.mark.parametrize(
    ("template", "count", "shared", "non_pr"),
    [
        (
            "build-template-container.yml", 13,
            {
                "Build in Container",
                "Build JavaScript bindings",
            },
            {
                "Build extensions and verify Python recovery authentication",
                "Run SQL-auth pool-key contracts (mssql-py-core)",
            },
        ),
        ("build-template-alpine.yml", 1, {"Rust Alpine container build"}, set()),
        ("test-mssql-python-odbc-template.yml", 1, {"Build mssql-odbc driver"}, set()),
        ("validation-stages.yml", 1, set(), set()),
    ],
)
def test_pr_capable_callers_do_not_receive_feed_credentials(template, count, shared, non_pr):
    steps = list(wrapper_steps(load_template(template)))
    assert len(steps) == count
    assert {step["displayName"] for step in steps} >= shared
    assert {step["displayName"] for step in steps} >= non_pr
    for step in steps:
        env = step.get("env", {})
        assert not any(name in env for name in (*_TOKENS, *_PROVIDERS))
        if step["displayName"] in shared | non_pr:
            assert env[_NON_PR_ENV] == {name: f"$({name})" for name in _TOKENS}
            if step["displayName"] in non_pr and "condition" in step:
                assert "ne(variables['Build.Reason'], 'PullRequest')" in step["condition"]
        else:
            assert "eq(variables['Build.Reason'], 'PullRequest')" in step["condition"]
            assert _NON_PR_ENV not in env
        pr_env = {key: value for key, value in env.items() if key != _NON_PR_ENV}
        assert "CARGO_" not in str(pr_env)
        assert "CARGO_" not in step.get("script", step.get("bash", ""))


def test_authentication_and_feed_config_remain_non_pr_only():
    template = load_template("cargo-authenticate-template.yml")

    def steps(value):
        if isinstance(value, dict):
            if "displayName" in value:
                yield value
            for child in value.values():
                yield from steps(child)
        elif isinstance(value, list):
            for child in value:
                yield from steps(child)

    tasks = list(steps(template))
    assert len(tasks) == 3
    assert all(task["condition"] == "ne(variables['Build.Reason'], 'PullRequest')" for task in tasks)


def test_regressions_are_wired_without_removing_existing_selectors():
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    windows = next(job for job in build["jobs"] if job.get("job") == "Build_Windows")
    step = next(
        step for step in windows["steps"]
        if step.get("displayName") == "Unit test packaging scripts and pipeline configuration"
    )
    command = next(line for line in step["pwsh"].splitlines() if "python -m pytest" in line)
    selectors = {
        "scripts/test_inject_odbc.py",
        "scripts/test_verify_python_wheels.py",
        "scripts/test_release_pipeline.py",
        "scripts/test_validation_pipeline.py",
        "scripts/test_repair_glibc_wheels.py",
        "scripts/test_bump_released_versions.py",
        "scripts/test_bump_mssql_python_release.py",
        "scripts/test_python_wheel_install.py",
        "scripts/test_docker_cargo_run.py",
    }
    if (_ROOT / "scripts" / "test_dependency_intake.py").exists():
        selectors.add("scripts/test_dependency_intake.py")
    assert selectors <= set(command.split())
    assert not step.get("continueOnError", False)


def test_linux_job_enforces_bash_regressions():
    stages = load_template("validation-stages.yml")["stages"]
    build = next(stage for stage in stages if stage["stage"] == "Build")
    linux = next(job for job in build["jobs"] if job.get("job") == "Build_Linux")
    step = next(
        step for step in linux["steps"]
        if step.get("displayName") == "Unit test Bash pipeline scripts"
    )
    assert step["bash"].startswith("set -euo pipefail\n")
    command = next(line for line in step["bash"].splitlines() if "-m pytest" in line)
    assert "scripts/test_docker_cargo_run.py" in command.split()
    assert "scripts/test_pre_commit_hook.py" in command.split()
    assert step.get("condition", "succeeded()") == "succeeded()"
    assert not step.get("continueOnError", False)
