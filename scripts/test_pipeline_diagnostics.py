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