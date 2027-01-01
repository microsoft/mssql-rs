# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Regression tests for failure handling in validation pipeline steps."""

import os
import secrets
import shutil
import subprocess
from pathlib import Path

import pytest
import yaml

_ROOT = Path(__file__).parents[1]
_TEMPLATES = _ROOT / ".pipeline" / "templates"
_BASH = shutil.which("bash")


def _password(suffix=""):
    return secrets.token_hex(12) + suffix


def _find_step(node, name):
    if isinstance(node, dict):
        if node.get("displayName") == name:
            return node
        node = list(node.values())
    if isinstance(node, list):
        for item in node:
            found = _find_step(item, name)
            if found:
                return found
    return None


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("fetch_exit,probe_exit", [(0, 0), (47, 0), (47, 42)])
def test_pycore_cargo_fetch_failure_reports_toolchain_without_repair(tmp_path, fetch_exit, probe_exit):
    script_path = _ROOT / ".pipeline" / "scripts" / "containerized-pycore-rust-test.sh"
    script = script_path.read_text(encoding="utf-8").replace("/tmp/pycore-rust-venv", "$PWD/venv")
    script = script.replace("/workspace", "$HOME")
    (tmp_path / ".cargo").mkdir()
    (tmp_path / ".cargo" / "env").touch()
    (tmp_path / "mssql-py-core").mkdir()
    stubs = r"""
export HOME="$PWD"
export RUSTUP_AUTO_INSTALL=1
python3() {
    test "$*" = "-m venv $HOME/venv" || return 99
    mkdir -p "$HOME/venv/bin"
    cat > "$HOME/venv/bin/python" <<'PYTHON'
#!/bin/bash
case "$*" in
    "-m pip "*) exit 0 ;;
    "-c "*) echo "$HOME/venv/lib"; exit 0 ;;
    *) echo "python:$*" >> "$HOME/trace" ;;
esac
PYTHON
    chmod +x "$HOME/venv/bin/python"
}
cargo() {
    echo "cargo:$*" >> "$HOME/trace"
    case "$*" in
        fetch) return "$FETCH_EXIT" ;;
        "llvm-cov report "*) return 0 ;;
        "llvm-cov clean "*|"llvm-cov nextest "*) return 0 ;;
        *) return 98 ;;
    esac
}
timeout() {
    echo "probe:$RUSTUP_AUTO_INSTALL:$*" >> "$HOME/trace"
    if [ "$PROBE_EXIT" != 0 ]; then
        return "$PROBE_EXIT"
    fi
    case "$*" in
        "--kill-after=2s 8s rustup show profile") echo "default" ;;
        "--kill-after=2s 8s rustup show active-toolchain") echo "1.99-x86_64-unknown-linux-gnu" ;;
        "--kill-after=2s 8s rustup component list --installed") echo "rustc-x86_64-unknown-linux-gnu" ;;
        *) return 97 ;;
    esac
}
"""
    result = subprocess.run(
        [_BASH, "-c", stubs + script], cwd=tmp_path,
        env={**os.environ, "FETCH_EXIT": str(fetch_exit), "PROBE_EXIT": str(probe_exit)},
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == fetch_exit, result.stdout + result.stderr
    trace = ["cargo:fetch"]
    if fetch_exit:
        trace.extend([
            "probe:0:--kill-after=2s 8s rustup show profile",
            "probe:0:--kill-after=2s 8s rustup show active-toolchain",
            "probe:0:--kill-after=2s 8s rustup component list --installed",
        ])
        output = [
            "==> Preparing Python consumers for embedded Python tests...",
            "==> Running mssql-py-core Rust unit tests with coverage...",
        ]
        messages = ["##[warning]cargo fetch failed (exit 47); checking the installed Rust toolchain."]
        if probe_exit:
            messages.extend([
                "Could not read the Rustup profile.",
                "Could not identify the active Rust toolchain.",
                "Could not list installed Rust components.",
            ])
        else:
            output.extend(["default", "1.99-x86_64-unknown-linux-gnu", "rustc-x86_64-unknown-linux-gnu"])
        assert result.stdout.splitlines() == output
        assert result.stderr.splitlines() == messages
    else:
        trace.extend([
            "cargo:llvm-cov clean --workspace",
            "cargo:llvm-cov nextest --frozen --profile ci --no-fail-fast --no-report",
            "cargo:llvm-cov nextest --frozen --test pool_sql -E test(live_) "
            "--run-ignored only --profile pool-sql --no-fail-fast --no-report",
            f"python:{tmp_path.as_posix()}/.pipeline/scripts/run-sql-pool-keys.py --llvm-cov --parser-only",
            "cargo:llvm-cov report --ignore-filename-regex (^|/)mssql-tds/ "
            f"--cobertura --output-path {tmp_path.as_posix()}/target/pycore-rust-cobertura.xml",
        ])
        assert not result.stderr
    observed = (tmp_path / "trace").read_text().splitlines()
    if os.name == "nt":
        observed = [line.replace(f"/{tmp_path.drive[0].lower()}/", f"{tmp_path.drive}/") for line in observed]
    assert observed == trace


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("download_exit", [0, 6])
def test_macos_js_setup_stops_at_failed_installer_download(tmp_path, download_exit):
    template = yaml.safe_load((_TEMPLATES / "install-dependencies.yml").read_text(encoding="utf-8"))
    setup = _find_step(template, "Install JS dependencies for MacOS")
    stubs = r"""
export TMPDIR="$PWD"
unset NODE_ENV_READY
curl() {
    local output=/dev/stdout
    local args=()
    while [ "$#" -gt 0 ]; do
        if [ "$1" = "--output" ]; then
            output="$2"
            shift 2
        else
            args+=("$1")
            shift
        fi
    done
    printf 'curl:%s\n' "${args[*]}" >&2
    printf '%s\n' 'echo "installer executed"' > "$output"
    return "$DOWNLOAD_EXIT"
}
fnm() {
    if [ "$*" = "env --shell bash" ]; then
        printf '%s\n' 'export NODE_ENV_READY=yes'
    else
        test "$NODE_ENV_READY" = yes || return 9
        echo "fnm:$*"
    fi
}
npm() { echo "npm:$*"; }
corepack() { echo "corepack:$*"; }
"""
    result = subprocess.run(
        [_BASH, "-c", stubs + setup["script"]], cwd=tmp_path,
        env={**os.environ, "DOWNLOAD_EXIT": str(download_exit)},
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == download_exit, result.stdout + result.stderr
    assert result.stderr.strip() == (
        "curl:-fsSL --retry 2 --retry-all-errors --connect-timeout 10 "
        "--max-time 30 --retry-max-time 60 https://fnm.vercel.app/install"
    )
    assert not list(tmp_path.glob("fnm-install.*"))
    if download_exit:
        assert not result.stdout
    else:
        assert [line for line in result.stdout.splitlines() if not line.startswith("##vso[")] == [
            "installer executed", "fnm:install 20", "fnm:use 20",
            "npm:install --global yarn", "corepack:enable",
        ]


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    "first,second,build,status",
    [(0, 0, 0, 0), (61, 0, 0, 0), (61, 72, 0, 72), (0, 0, 56, 56)],
)
def test_native_js_build_only_retries_the_pinned_node_install(tmp_path, first, second, build, status):
    template = yaml.safe_load((_TEMPLATES / "build-template.yml").read_text(encoding="utf-8"))
    step = _find_step(template, "Build JS Integration")
    (tmp_path / "mssql-js" / "lib" / "generated").mkdir(parents=True)
    stubs = r"""
export HOME="$PWD"
fnm() {
    echo "fnm:$*" >> "$HOME/trace"
    case "$1" in
        env|use) return 0 ;;
        install)
            if [ -f "$HOME/install-attempted" ]; then
                return "$SECOND"
            fi
            touch "$HOME/install-attempted"
            return "$FIRST"
            ;;
        *) return 99 ;;
    esac
}
sleep() { echo "sleep:$*" >> "$HOME/trace"; }
corepack() {
    echo "corepack:$*" >> "$HOME/trace"
    if [ "$*" = "yarn build" ]; then
        return "$BUILD"
    fi
}
"""
    result = subprocess.run(
        [_BASH, "-c", stubs + step["bash"]], cwd=tmp_path,
        env={**os.environ, "FIRST": str(first), "SECOND": str(second), "BUILD": str(build)},
        capture_output=True, text=True, timeout=30,
    )
    trace = ["fnm:env", "fnm:install 22.23.5"]
    if first:
        trace += ["sleep:5", "fnm:install 22.23.5"]
        assert "fnm install 22.23.5 failed (exit 61); retrying once." in result.stdout
    else:
        assert "retrying" not in result.stdout
    if not second:
        trace += ["fnm:use 22.23.5", "corepack:yarn install --immutable", "corepack:yarn build"]
        if not build:
            trace += [
                "corepack:yarn format:check",
                "corepack:yarn buildapi",
                "corepack:yarn exec ava __test__/unittests/dependency_tooling.spec.mjs",
            ]
    assert result.returncode == status, result.stdout + result.stderr
    assert (tmp_path / "trace").read_text().splitlines() == trace


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(
    "os_type,status,sdk_case",
    [
        ("MacOS", 0, "missing"),
        ("MacOS", 57, "missing"),
        ("MacOS", 57, "override"),
        ("MacOS", 57, "unresolved"),
        ("Linux", 57, "missing"),
    ],
)
def test_clippy_failure_reports_the_macos_sdk_without_changing_status(tmp_path, os_type, status, sdk_case):
    template = yaml.safe_load((_TEMPLATES / "build-template.yml").read_text(encoding="utf-8"))
    selector = "${{ if and(eq(parameters.enableClippy, true), ne(parameters.osType, 'Windows')) }}"
    step, = next(group[selector] for group in template["steps"] if selector in group)
    script = step["script"].replace("${{ parameters.osType }}", os_type)
    clippy = tmp_path / "scripts" / "bclippy.sh"
    clippy.parent.mkdir()
    clippy.write_text('#!/bin/bash\necho "clippy" >> trace\nexit "$CLIPPY_STATUS"\n', newline="\n")
    header = "usr/include/sys/_pthread/_pthread_rwlock_t.h"
    if sdk_case == "override":
        path = tmp_path / "sdk override" / header
        path.parent.mkdir(parents=True)
        path.touch()
    stubs = r"""
unset SDKROOT
case "$SDK_CASE" in
    override) export SDKROOT="$PWD/sdk override" ;;
    unresolved) export SDKROOT=unavailable ;;
esac
chmod +x ./scripts/bclippy.sh
xcode-select() { echo "xcode-select:$*" >> trace; echo "/Applications/active/Developer"; }
xcrun() {
    echo "xcrun:$*" >> trace
    if [ "$SDK_CASE" = unresolved ]; then return 42; fi
    echo "$PWD/default-sdk"
}
"""
    result = subprocess.run(
        [_BASH, "-c", stubs + script], cwd=tmp_path,
        env={**os.environ, "CLIPPY_STATUS": str(status), "SDK_CASE": sdk_case},
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == status, result.stdout + result.stderr
    trace = ["clippy"]
    if status and os_type == "MacOS":
        trace.append("xcode-select:-p")
        assert "/Applications/active/Developer" in result.stdout
        diagnostic = result.stdout.splitlines()[-1]
        if sdk_case == "override":
            assert diagnostic.startswith("macOS SDK header readable: ")
            assert diagnostic.endswith(f"/sdk override/{header}")
        elif sdk_case == "unresolved":
            trace.append("xcrun:--sdk unavailable --show-sdk-path")
            assert diagnostic == "##[warning]Could not resolve the macOS SDK path."
        else:
            trace.append("xcrun:--sdk macosx --show-sdk-path")
            assert diagnostic.startswith("##[warning]macOS SDK header missing or unreadable: ")
            assert diagnostic.endswith(f"/default-sdk/{header}")
    else:
        assert result.stdout == ""
    assert (tmp_path / "trace").read_text().splitlines() == trace


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize("status", [0, 1])
def test_kerberos_configure_step_fails_when_setup_fails(tmp_path, status):
    step = _find_step(yaml.safe_load((_TEMPLATES / "kerberos-test-template.yml").read_text(encoding="utf-8")), "Configure Kerberos (once)")
    setup = tmp_path / "kerberos-test" / "configure-kerberos.sh"
    setup.parent.mkdir()
    setup.write_text(f"#!/bin/bash\nexit {status}\n", newline="\n")
    setup.chmod(0o755)
    result = subprocess.run(
        [_BASH, "-c", step["script"]], cwd=tmp_path, capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == status, result.stdout + result.stderr
    assert ("Kerberos configured" in result.stdout) == (status == 0)


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
def test_kerberos_user_setup_logs_redacted_samba_error(tmp_path):
    sa_password = _password()
    # Shell and pattern metacharacters check the redaction matches the password literally.
    secret = _password("$-[x]*")
    work = tmp_path / "kerberos-test"
    work.mkdir()
    shutil.copyfile(_ROOT / "kerberos-test" / "configure-kerberos.sh", work / "configure-kerberos.sh")
    (work / ".env").write_text(
        f"KERBEROS_SA_PASSWORD={sa_password}\nKERBEROS_TEST_USER_PASSWORD='{secret}'\n", newline="\n",
    )
    stub = tmp_path / "bin"
    stub.mkdir()
    (stub / "docker").write_text(
        "#!/bin/bash\n"
        'case "$*" in\n'
        '  "exec samba-dc samba-tool user list") exit 0 ;;\n'
        '  "exec samba-dc samba-tool user create testuser "*)\n'
        '    echo "Usage noise" >&2; echo "ERROR(ldb): Failed to add user with $7: busy" >&2; exit 1 ;;\n'
        '  inspect*) echo healthy ;;\n'
        '  *) echo "unexpected docker $*" >&2; exit 2 ;;\n'
        "esac\n",
        newline="\n",
    )
    (stub / "sleep").write_text("#!/bin/bash\nexit 0\n", newline="\n")
    for tool in ("docker", "sleep"):
        (stub / tool).chmod(0o755)
    result = subprocess.run(
        [_BASH, str(work / "configure-kerberos.sh")], cwd=tmp_path,
        env=dict(os.environ, PATH=f"{stub}{os.pathsep}{os.environ['PATH']}"),
        capture_output=True, text=True, timeout=60,
    )
    out = result.stdout + result.stderr
    assert result.returncode == 1, out
    attempts = [line for line in out.splitlines() if line.startswith("  Attempt ")]
    assert attempts == [
        f"  Attempt {n}/10: testuser not ready yet "
        "(ERROR(ldb): Failed to add user with [redacted]: busy), retrying in 3s..."
        for n in range(1, 11)
    ]
    assert "samba-dc health: healthy" in out
    assert secret not in out
    assert sa_password not in out


@pytest.mark.skipif(_BASH is None, reason="Bash is required")
@pytest.mark.parametrize(("present", "can_stage", "expected"), [
    (False, True, "Nextest archive missing before artifact staging; downstream distro tests may not find the build drop."),
    (True, False, "Copying the nextest archive to artifact staging failed (exit 1)."),
    (True, True, "Nextest archive staged."),
])
def test_archive_diagnostics_keep_existing_copy_outcome(tmp_path, present, can_stage, expected):
    template = yaml.safe_load((_TEMPLATES / "build-template-container.yml").read_text(encoding="utf-8"))
    step = next(s for s in template["steps"] if s.get("displayName") == "Copy nextest archive")
    source = tmp_path / "source with spaces"
    stage = tmp_path / "stage with spaces"
    source.mkdir()
    if can_stage:
        stage.mkdir()
    archive = "tdslib-nextest.tar.zst"
    if present:
        (source / archive).write_bytes(b"fixture")
    script = (step["script"].replace("$(Build.SourcesDirectory)", source.as_posix())
              .replace("$(Build.ArtifactStagingDirectory)", stage.as_posix()))
    run = subprocess.run([_BASH, "-s"], input=script, text=True, capture_output=True)
    assert run.returncode == 0, run.stdout + run.stderr
    if present:
        assert run.stdout.splitlines() == [
            "Nextest archive found; staging for the build drop.", expected,
            "##vso[task.setvariable variable=ARCHIVE_NAME;isOutput=false]tdslib-nextest.tar.zst",
        ]
    else:
        assert run.stdout.splitlines() == [expected]
    if present and can_stage:
        assert (stage / archive).read_bytes() == b"fixture"
    else:
        assert not (stage / archive).exists()