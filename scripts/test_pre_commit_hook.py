# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""dev/hooks/pre-commit, run against a scratch repository with a mocked cargo."""

import os
import shutil
import subprocess
from pathlib import Path

import pytest

_ROOT = Path(__file__).parents[1]
_BASH = shutil.which("bash")
_CRATES = (".", "mssql-py-core", "mssql-mock-tds-py")

# Fails in the directory named by FAIL_IN and reformats lib.rs in the one named by
# REFORMAT_IN, so each case drives one of the hook's outcomes.
_CARGO = """#!/bin/bash
here="$(basename "$PWD")"
[ "$PWD" = "$REPO" ] && here=.
[ "$here" = "${FAIL_IN:-}" ] && { echo "cargo fmt failed in $here" >&2; exit 1; }
[ "$here" = "${REFORMAT_IN:-}" ] && printf 'fn main() {}\\n' > src/lib.rs
exit 0
"""


def _require_bash():
    if _BASH is None:
        if os.name == "nt":
            pytest.skip("Bash execution is enforced by the Linux pipeline job")
        pytest.fail("Bash is required for the pre-commit hook tests")
    return _BASH


def _make_hook_runner(tmp_path):
    bash = _require_bash()
    repo = tmp_path / "repo"
    for crate in _CRATES:
        (repo / crate / "src").mkdir(parents=True, exist_ok=True)
        (repo / crate / "src" / "lib.rs").write_text("fn main(){}\n", encoding="utf-8")
    hook = repo / "pre-commit"
    shutil.copyfile(_ROOT / "dev" / "hooks" / "pre-commit", hook)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    cargo = bin_dir / "cargo"
    cargo.write_text(_CARGO, encoding="utf-8", newline="\n")
    cargo.chmod(0o755)
    empty_hooks = tmp_path / "empty-hooks"
    empty_hooks.mkdir()
    git = [
        "git", "-c", "user.name=t", "-c", "user.email=t@example.com",
        "-c", "commit.gpgsign=false", "-c", f"core.hooksPath={empty_hooks}",
    ]
    for args in (["init", "-q"], ["add", "-A"], ["commit", "-q", "-m", "init"]):
        subprocess.run([*git, *args], cwd=repo, check=True)

    def run(**env):
        # cd converts the directory to Bash's own form, which Git Bash needs in PATH.
        shell = 'export PATH="$(cd "$MOCK_BIN" && pwd):$PATH" REPO="$PWD"; bash ./pre-commit'
        return subprocess.run(
            [bash, "-c", shell],
            cwd=repo,
            env={**os.environ, "MOCK_BIN": str(bin_dir), **env},
            capture_output=True,
            text=True,
        )

    return run


@pytest.fixture
def run_hook(tmp_path):
    return _make_hook_runner(tmp_path)


def test_installer_reports_all_format_targets(tmp_path):
    bash = _require_bash()
    subprocess.run(["git", "init", "-q", "--template="], cwd=tmp_path, check=True)
    dev = tmp_path / "dev"
    (dev / "hooks").mkdir(parents=True)
    shutil.copyfile(_ROOT / "dev" / "hooks" / "pre-commit", dev / "hooks" / "pre-commit")
    installer = dev / "setup-hooks.sh"
    shutil.copyfile(_ROOT / "dev" / "setup-hooks.sh", installer)

    result = subprocess.run(
        [bash, str(installer)], cwd=tmp_path, capture_output=True, encoding="utf-8"
    )
    assert result.returncode == 0, result.stdout + result.stderr
    scope = next(line for line in result.stdout.splitlines() if "'cargo fmt'" in line)
    targets = ["the workspace" if crate == "." else crate for crate in _CRATES]
    assert scope.strip() == (
        f"- Run 'cargo fmt' on {', '.join(targets[:-1])}, and {targets[-1]} before each commit"
    )


def test_a_clean_tree_passes(run_hook):
    result = run_hook()
    assert result.returncode == 0, result.stdout + result.stderr
    assert "formatting check passed" in result.stdout


@pytest.mark.parametrize("use_template", [False, True], ids=["configured", "template"])
def test_setup_ignores_inherited_pre_commit_hook(tmp_path, monkeypatch, use_template):
    hooks_dir = tmp_path / "template" / "hooks" if use_template else tmp_path / "user-hooks"
    hooks_dir.mkdir(parents=True)
    hook = hooks_dir / "pre-commit"
    hook.write_text(
        "#!/bin/sh\necho 'inherited pre-commit ran' >&2\nexit 73\n",
        encoding="ascii",
        newline="\n",
    )
    hook.chmod(0o755)
    if use_template:
        monkeypatch.setenv("GIT_TEMPLATE_DIR", str(hooks_dir.parent))
    monkeypatch.setenv("GIT_CONFIG_COUNT", "1")
    monkeypatch.setenv("GIT_CONFIG_KEY_0", "core.hooksPath")
    monkeypatch.setenv("GIT_CONFIG_VALUE_0", ".git/hooks" if use_template else str(hooks_dir))

    result = _make_hook_runner(tmp_path)()
    assert result.returncode == 0, result.stdout + result.stderr
    assert "formatting check passed" in result.stdout


@pytest.mark.parametrize("crate", _CRATES)
def test_a_failing_cargo_fmt_fails_the_hook(run_hook, crate):
    result = run_hook(FAIL_IN=crate)
    assert result.returncode != 0, result.stdout
    assert f"cargo fmt failed in {crate}" in result.stderr
    assert "formatting check passed" not in result.stdout


@pytest.mark.parametrize("crate", _CRATES)
def test_reformatted_files_fail_the_hook(run_hook, crate):
    result = run_hook(REFORMAT_IN=crate)
    assert result.returncode == 1, result.stdout + result.stderr
    assert (Path(crate) / "src" / "lib.rs").as_posix() in result.stdout.splitlines()
