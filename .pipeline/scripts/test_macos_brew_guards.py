# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Fail-closed Homebrew allowlist audit and live Bash tests for macOS CI guards.

Runs under `python3 -m unittest discover -s .pipeline/scripts -p 'test_*.py' -v`
in Build_Linux using Python stdlib only.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
PIPELINE_DIR = REPO_ROOT / ".pipeline"
HELPER_SCRIPT = HERE / "ensure-macos-brew-pkg.sh"
HELPER_REL_POSIX = ".pipeline/scripts/ensure-macos-brew-pkg.sh"
BASH = shutil.which("bash")

# Match standalone `brew` tokens (including `/usr/local/bin/brew`, `'brew`,
# `$(brew`, `!brew`, etc.) while ignoring hyphen/dot-embedded filenames such as
# `ensure-macos-brew-pkg.sh` or `install-brew-bottle.py`.
_BREW_TOKEN_RE = re.compile(r"(?<![A-Za-z0-9_.-])brew(?![A-Za-z0-9_.-])")
_FORMULA_RE = r"[A-Za-z0-9][A-Za-z0-9@._+-]*"
_ALLOWED_BREW_SUFFIX_RE = re.compile(
    rf"^(?:\s+--prefix\s+{_FORMULA_RE}|\s+list\s+--versions\s+{_FORMULA_RE})(?=$|[\s)\"'`;|&>])"
)
_ALLOWED_COMMAND_V_PREFIX_RE = re.compile(
    r"(?:^|[\s;|&])command\s+-[pvV]*[vV][pvV]*\s+$"
)

EXPECTED_HELPER_CALLS: tuple[tuple[str, str], ...] = (
    (
        ".pipeline/templates/build-template.yml",
        "bash .pipeline/scripts/ensure-macos-brew-pkg.sh --command cmake cmake",
    ),
    (
        ".pipeline/templates/install-dependencies.yml",
        "bash .pipeline/scripts/ensure-macos-brew-pkg.sh python",
    ),
    (
        ".pipeline/templates/install-dependencies.yml",
        "bash .pipeline/scripts/ensure-macos-brew-pkg.sh krb5",
    ),
    (
        ".pipeline/templates/test-mssql-python-macos-template.yml",
        "bash .pipeline/scripts/ensure-macos-brew-pkg.sh --command cmake cmake",
    ),
    (
        ".pipeline/templates/validation-stages.yml",
        "bash .pipeline/scripts/ensure-macos-brew-pkg.sh --command cmake cmake",
    ),
    (
        ".pipeline/templates/validation-stages.yml",
        "bash .pipeline/scripts/ensure-macos-brew-pkg.sh unixodbc",
    ),
)


def _require_bash(test: unittest.TestCase) -> str:
    if BASH is None:
        if sys.platform.startswith("linux"):
            test.fail("Bash is required on Linux CI to verify macOS brew guard scripts")
        test.skipTest("Bash is required")
    return BASH


def _write_exec(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8", newline="\n")
    path.chmod(0o755)


def audit_pipeline_brew_allowlist(
    pipeline_dir: Path, root: Path
) -> tuple[int, list[str]]:
    """Fail-closed scan of every `.pipeline/**/*.{yml,yaml}` and `.pipeline/scripts/**/*.sh`.

    Every standalone `brew` token on any non-comment line outside
    `ensure-macos-brew-pkg.sh` is rejected unless it is literally one of the
    read-only forms: `brew --prefix <formula>`, `brew list --versions <formula>`,
    or `command -v`/`-V` querying `brew`.
    """
    violations: list[str] = []
    targets: list[Path] = sorted(
        list(pipeline_dir.rglob("*.yml")) + list(pipeline_dir.rglob("*.yaml"))
    )
    scripts_dir = pipeline_dir / "scripts"
    if scripts_dir.is_dir():
        targets.extend(sorted(scripts_dir.rglob("*.sh")))

    scanned = 0
    for path in targets:
        rel_path = path.relative_to(root).as_posix()
        if rel_path == HELPER_REL_POSIX:
            continue
        scanned += 1
        for line_no, raw_line in enumerate(
            path.read_text(encoding="utf-8").splitlines(), start=1
        ):
            stripped = raw_line.lstrip(" \t")
            if not stripped or stripped.startswith("#"):
                continue
            for match in _BREW_TOKEN_RE.finditer(raw_line):
                prefix = raw_line[: match.start()]
                suffix = raw_line[match.end() :]
                is_readonly_brew = bool(_ALLOWED_BREW_SUFFIX_RE.match(suffix))
                is_command_v_query = bool(
                    "$(" not in prefix
                    and "`" not in prefix
                    and _ALLOWED_COMMAND_V_PREFIX_RE.search(prefix)
                    and (not suffix or suffix[0] in " \t;|&>")
                    and ")" not in suffix
                    and "`" not in suffix
                )
                if not (is_readonly_brew or is_command_v_query):
                    violations.append(
                        f"{rel_path}:{line_no}: disallowed direct 'brew' usage "
                        f"({stripped!r}); route installs through {HELPER_REL_POSIX}"
                    )
    return scanned, violations


def _extract_install_macos_deps_script() -> str:
    """Extract the literal `script: |` body for `Install MacOS dependencies`."""
    path = REPO_ROOT / ".pipeline" / "templates" / "install-dependencies.yml"
    lines = path.read_text(encoding="utf-8").splitlines()
    marker = 'displayName: "Install MacOS dependencies"'
    display_idx = next(
        idx for idx, line in enumerate(lines) if line.strip() == marker
    )
    script_idx = next(
        idx
        for idx in range(display_idx - 1, -1, -1)
        if lines[idx].strip() == "- script: |"
    )
    body_lines = lines[script_idx + 1 : display_idx]
    non_empty = [line for line in body_lines if line.strip()]
    indent = min(len(line) - len(line.lstrip(" ")) for line in non_empty)
    return "\n".join(line[indent:] if line.strip() else "" for line in body_lines) + "\n"


class PipelineBrewAllowlistAuditTests(unittest.TestCase):
    def test_pipeline_has_zero_direct_mutating_brew_calls_and_wires_helper(self) -> None:
        scanned, violations = audit_pipeline_brew_allowlist(PIPELINE_DIR, REPO_ROOT)
        self.assertGreaterEqual(
            scanned,
            60,
            f"Expected scanner to walk all .pipeline YAML and shell files, got {scanned}",
        )
        self.assertEqual(violations, [], "\n".join(violations))

        for rel_path, expected_call in EXPECTED_HELPER_CALLS:
            text = (REPO_ROOT / rel_path).read_text(encoding="utf-8")
            self.assertIn(
                expected_call,
                text,
                f"Missing expected helper call in {rel_path}: {expected_call}",
            )

    def test_helper_script_is_lf_and_sets_no_upgrade_env(self) -> None:
        raw = HELPER_SCRIPT.read_bytes()
        self.assertNotIn(b"\r", raw, "ensure-macos-brew-pkg.sh must use LF line endings")
        self.assertTrue(raw.startswith(b"#!/usr/bin/env bash\n"))
        text = raw.decode("utf-8")
        self.assertIn("set -euo pipefail", text)
        self.assertIn(
            'HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install "$formula"',
            text,
        )
        for forbidden in (
            "brew uninstall",
            "brew upgrade",
            "brew reinstall",
            "brew update",
            "brew remove",
            "brew rm",
        ):
            self.assertNotIn(forbidden, text)

    def test_allowlist_scanner_rejects_all_bypass_mutants(self) -> None:
        mutants = [
            ("unguarded_install.yml", "steps:\n- script: |\n    brew install krb5\n"),
            (
                "uninstall_cmake.yml",
                "steps:\n- script: |\n    brew uninstall cmake --ignore-dependencies || true\n",
            ),
            ("upgrade_unixodbc.yml", "steps:\n- bash: |\n    brew upgrade unixodbc\n"),
            ("reinstall_krb5.yml", "steps:\n- script: |\n    brew reinstall krb5\n"),
            ("brew_update.yml", "steps:\n- script: |\n    brew update\n"),
            (
                "single_quoted_trailing_comment.yml",
                "steps:\n- script: 'brew uninstall cmake' # remove old version\n",
            ),
            (
                "double_quoted_trailing_comment.yml",
                'steps:\n- script: "brew uninstall cmake" # remove old version\n',
            ),
            (
                "folded_yaml_scalar.yml",
                "steps:\n- script: >\n    brew\n    uninstall cmake\n",
            ),
            (
                "inline_case_arm.yml",
                "steps:\n- script: |\n    case Darwin in Darwin) brew uninstall cmake ;; esac\n",
            ),
            (
                "multiline_case_arm.yml",
                "steps:\n- script: |\n    case \"$OS\" in\n      Darwin)\n        brew install cmake\n        ;;\n    esac\n",
            ),
            (
                "uncalled_function_export.yml",
                "steps:\n- script: |\n"
                "    f() { export HOMEBREW_NO_AUTO_UPDATE=1; export HOMEBREW_NO_INSTALL_UPGRADE=1; }\n"
                "    if ! command -v cmake >/dev/null 2>&1; then\n      brew install cmake\n    fi\n",
            ),
            (
                "conditional_branch_export.yml",
                "steps:\n- script: |\n"
                "    if false; then export HOMEBREW_NO_AUTO_UPDATE=1; fi\n"
                "    if ! command -v cmake >/dev/null 2>&1; then brew install cmake; fi\n",
            ),
            (
                "bare_reassignment_clears_export.yml",
                "steps:\n- script: |\n"
                "    export HOMEBREW_NO_AUTO_UPDATE=1; HOMEBREW_NO_AUTO_UPDATE=\n"
                "    if ! command -v cmake >/dev/null 2>&1; then brew install cmake; fi\n",
            ),
            (
                "negated_if_brew_install.yml",
                "steps:\n- script: |\n    if ! brew install cmake; then echo failed; fi\n",
            ),
            (
                "negated_brew_uninstall.yml",
                "steps:\n- script: |\n    ! brew uninstall cmake\n",
            ),
            (
                "command_prefix_install.yml",
                "steps:\n- script: |\n    command brew install cmake\n",
            ),
            (
                "command_prefix_uninstall.yml",
                "steps:\n- script: |\n    command brew uninstall cmake\n",
            ),
            (
                "exec_sudo_full_path.yml",
                "steps:\n- script: |\n    exec sudo /usr/local/bin/brew install krb5\n",
            ),
            (
                "command_v_subshell_install.yml",
                "steps:\n- script: |\n    $(command -v brew) install cmake\n",
            ),
            (
                "command_v_subshell_uninstall.yml",
                "steps:\n- script: |\n    $(command -v brew) uninstall cmake\n",
            ),
            (
                "command_v_spaced_subshell_install.yml",
                "steps:\n- script: |\n    $( command -v brew ) install cmake\n",
            ),
            (
                "command_v_backtick_uninstall.yml",
                "steps:\n- script: |\n    `command -v brew` uninstall cmake\n",
            ),
            (
                "prefix_chained_with_uninstall.yml",
                'steps:\n- script: |\n    echo "$(brew --prefix krb5)" && brew uninstall cmake\n',
            ),
            ("yaml_extension.yaml", "steps:\n- script: |\n    brew install krb5\n"),
            (
                "scripts/stray_brew.sh",
                "#!/usr/bin/env bash\nset -euo pipefail\nbrew install unixodbc\n",
            ),
        ]

        for rel_file, content in mutants:
            with self.subTest(mutant=rel_file):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    pipe = root / ".pipeline"
                    target = pipe / rel_file
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text(content, encoding="utf-8", newline="\n")
                    _, violations = audit_pipeline_brew_allowlist(pipe, root)
                    self.assertNotEqual(
                        violations,
                        [],
                        f"Mutant {rel_file} escaped the fail-closed brew allowlist",
                    )

    def test_allowlist_scanner_accepts_readonly_and_helper_controls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pipe = root / ".pipeline"
            (pipe / "templates").mkdir(parents=True)
            (pipe / "scripts").mkdir(parents=True)
            (pipe / "templates" / "valid.yml").write_text(
                """\
steps:
- script: |
    set -euo pipefail
    # Pure comment lines mentioning `brew install foo` or `brew uninstall bar` are ignored.
    bash .pipeline/scripts/ensure-macos-brew-pkg.sh --command cmake cmake
    bash .pipeline/scripts/ensure-macos-brew-pkg.sh unixodbc
    command -v brew >/dev/null 2>&1
    command -V brew >/dev/null 2>&1
    brew list --versions krb5 >/dev/null 2>&1
    PREFIX="$(brew --prefix krb5)"
    CMAKE_PREFIX_PATH="$(brew --prefix unixodbc)${CMAKE_PREFIX_PATH:+:$CMAKE_PREFIX_PATH}"
  displayName: 'Valid read-only Homebrew and helper usage'
""",
                encoding="utf-8",
                newline="\n",
            )
            (pipe / "scripts" / "comment_only.sh").write_text(
                "#!/usr/bin/env bash\n# Historical note: brew install docker used to build from source.\n",
                encoding="utf-8",
                newline="\n",
            )
            _, violations = audit_pipeline_brew_allowlist(pipe, root)
            self.assertEqual(violations, [], "\n".join(violations))


FAKE_BREW = """\
#!/bin/bash
printf 'brew|%s|%s|%s\\n' "${HOMEBREW_NO_AUTO_UPDATE:-}" "${HOMEBREW_NO_INSTALL_UPGRADE:-}" "$*" >> "${FAKE_BREW_LOG:?}"
case "${1:-}" in
  list)
    pkg="${@: -1}"
    if [ -f "${FAKE_INSTALLED_DIR:?}/${pkg}" ]; then
      printf '%s 1.0.0\\n' "$pkg"
      exit 0
    fi
    exit 1
    ;;
  install)
    pkg="${@: -1}"
    if [ "${FAKE_INSTALL_FAIL:-}" = "$pkg" ]; then
      printf 'simulated brew install failure for %s\\n' "$pkg" >&2
      exit 1
    fi
    printf 'installed\\n' > "${FAKE_INSTALLED_DIR:?}/${pkg}"
    if [ "$pkg" = "krb5" ] && [ -n "${FAKE_KRB5_READY_FLAG:-}" ]; then
      printf '1\\n' > "${FAKE_KRB5_READY_FLAG}"
    fi
    if [ "$pkg" = "python" ] && [ -n "${FAKE_PYTHON_STAGING:-}" ]; then
      # Model real Homebrew Python layout: `bin/python3` + `libexec/bin/python`
      # off default PATH, with PEP 668 externally-managed `pip` rejecting bare installs.
      "${FAKE_HOST_PYTHON:?}" -c '
import os, pathlib, shutil, sys
staging = pathlib.Path(sys.argv[1])
prefix = pathlib.Path(sys.argv[2])
for subdir, py_name, pip_name in (("bin", "python3", "pip3"), ("libexec/bin", "python", "pip")):
    dest = prefix / subdir
    dest.mkdir(parents=True, exist_ok=True)
    for src_name, dst_name in (("brew_python", py_name), ("brew_pip", pip_name)):
        target = dest / dst_name
        shutil.copyfile(staging / src_name, target)
        os.chmod(target, 0o755)
' "${FAKE_PYTHON_STAGING}" "${FAKE_PYTHON_PREFIX_HOST:?}"
      if [ -n "${FAKE_PYTHON_READY_FLAG:-}" ]; then
        printf '1\\n' > "${FAKE_PYTHON_READY_FLAG}"
      fi
    fi
    exit 0
    ;;
  --prefix)
    pkg="${2:-}"
    if [ "${FAKE_PREFIX_FAIL:-}" = "$pkg" ]; then
      printf 'simulated brew --prefix failure for %s\\n' "$pkg" >&2
      exit 1
    fi
    if [ "$pkg" = "krb5" ]; then
      if [ -n "${FAKE_KRB5_READY_FLAG:-}" ] && [ ! -f "${FAKE_KRB5_READY_FLAG}" ]; then
        printf '%s\\n' "${FAKE_MISSING_PREFIX:?}"
      else
        printf '%s\\n' "${FAKE_KRB5_PREFIX:?}"
      fi
      exit 0
    fi
    if [ "$pkg" = "python" ]; then
      if [ -n "${FAKE_PYTHON_READY_FLAG:-}" ] && [ ! -f "${FAKE_PYTHON_READY_FLAG}" ]; then
        printf '%s\\n' "${FAKE_MISSING_PREFIX:?}"
      else
        printf '%s\\n' "${FAKE_PYTHON_PREFIX:?}"
      fi
      exit 0
    fi
    printf '/opt/fake/%s\\n' "$pkg"
    exit 0
    ;;
  *)
    printf 'unexpected brew subcommand: %s\\n' "$*" >&2
    exit 99
    ;;
esac
"""

FAKE_SYSTEM_PYTHON = """\
#!/bin/bash
if [ "${1:-}" = "--version" ]; then
  printf 'Python 3.13.0\\n'
  exit 0
fi
if [ "${1:-}" = "-c" ]; then
  case "${2:-}" in
    *EXTERNALLY-MANAGED*) exit 1 ;;
    *) printf '/fake/system/python/prefix\\n'; exit 0 ;;
  esac
fi
exit 0
"""

FAKE_SYSTEM_PIP = """\
#!/bin/bash
printf 'pip|%s\\n' "$*" >> "${FAKE_CALL_LOG:?}"
if [ "${1:-}" = "--version" ]; then
  printf 'pip 26.0\\n'
fi
exit 0
"""

FAKE_VENV_PYTHON = """\
#!/bin/bash
if [ "${1:-}" = "--version" ]; then
  printf 'Python 3.13.0-venv\\n'
  exit 0
fi
if [ "${1:-}" = "-c" ]; then
  printf '%s\\n' "${FAKE_VENV_PREFIX:-/fake/venv}"
  exit 0
fi
exit 0
"""

FAKE_VENV_PIP = """\
#!/bin/bash
printf 'venv-pip|%s\\n' "$*" >> "${FAKE_CALL_LOG:?}"
if [ "${1:-}" = "--version" ]; then
  printf 'pip 26.0-venv\\n'
fi
exit 0
"""

# Homebrew Python refuses bare `pip install` (PEP 668) and materializes an
# isolated venv with working `python` and `pip` when invoked with `-m venv`.
FAKE_BREW_PYTHON = """\
#!/bin/bash
if [ "${1:-}" = "-m" ] && [ "${2:-}" = "venv" ] && [ -n "${3:-}" ]; then
  venv_dir="$3"
  printf 'venv|%s\\n' "$venv_dir" >> "${FAKE_CALL_LOG:?}"
  host_venv="$venv_dir"
  if command -v cygpath >/dev/null 2>&1; then
    host_venv="$(cygpath -w "$venv_dir")"
  fi
  "${FAKE_HOST_PYTHON:?}" -c '
import os, pathlib, shutil, sys
staging = pathlib.Path(sys.argv[1])
bin_dir = pathlib.Path(sys.argv[2]) / "bin"
bin_dir.mkdir(parents=True, exist_ok=True)
for src_name, dst_name in (("venv_python", "python"), ("venv_pip", "pip")):
    target = bin_dir / dst_name
    shutil.copyfile(staging / src_name, target)
    os.chmod(target, 0o755)
' "${FAKE_PYTHON_STAGING:?}" "$host_venv"
  exit 0
fi
if [ "${1:-}" = "--version" ]; then
  printf 'Python 3.13.0-brew\\n'
  exit 0
fi
if [ "${1:-}" = "-c" ]; then
  case "${2:-}" in
    *EXTERNALLY-MANAGED*) exit 0 ;;
    *) printf '/fake/brew/python/prefix\\n'; exit 0 ;;
  esac
fi
exit 0
"""

FAKE_BREW_PIP_PEP668 = """\
#!/bin/bash
printf 'brew-pip|%s\\n' "$*" >> "${FAKE_CALL_LOG:?}"
if [ "${1:-}" = "install" ]; then
  printf 'error: externally-managed-environment\\n' >&2
  exit 1
fi
if [ "${1:-}" = "--version" ]; then
  printf 'pip 26.0-brew\\n'
fi
exit 0
"""

FAKE_CMAKE = """\
#!/bin/bash
printf 'cmake version 4.4.3\\n'
exit 0
"""

FAKE_INSTALL_RUSTUP = """\
#!/bin/bash
printf 'install-rustup\\n' >> "${FAKE_CALL_LOG:?}"
exit 0
"""


class _IsolatedBashTestCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="macos-brew-guards-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.workspace = self.root / "work"
        self.workspace.mkdir()
        self.fake_bin = self.root / "bin"
        self.fake_bin.mkdir()
        self.agent_temp = self.root / "agent-temp"
        self.agent_temp.mkdir()
        self.installed_dir = self.root / "installed"
        self.installed_dir.mkdir()
        self.krb5_prefix = self.root / "opt-krb5"
        self.krb5_prefix.mkdir()
        self.python_prefix = self.root / "opt-python"
        self.missing_prefix = self.root / "does-not-exist"
        self.brew_log = self.root / "brew.log"
        self.call_log = self.root / "calls.log"
        self.staging = self.root / "staging"
        self.staging.mkdir()

        _write_exec(self.fake_bin / "bash", '#!/bin/bash\nexec /bin/bash "$@"\n')
        _write_exec(self.fake_bin / "brew", FAKE_BREW)
        helper_dst = self.workspace / ".pipeline" / "scripts" / "ensure-macos-brew-pkg.sh"
        helper_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(HELPER_SCRIPT, helper_dst)
        helper_dst.chmod(0o755)
        _write_exec(
            self.workspace / ".pipeline" / "scripts" / "install-rustup.sh",
            FAKE_INSTALL_RUSTUP,
        )
        _write_exec(
            self.workspace / ".pipeline" / "scripts" / "ensure-rust-toolchain.sh",
            '#!/bin/bash\nprintf "ensure-rust-toolchain\\n" >> "${FAKE_CALL_LOG:?}"\n',
        )

    def _mark_installed(self, pkg: str) -> None:
        (self.installed_dir / pkg).write_text("preinstalled\n", encoding="utf-8")

    def _read_brew_log(self) -> list[str]:
        if not self.brew_log.exists():
            return []
        return self.brew_log.read_text(encoding="utf-8").splitlines()

    def _read_call_log(self) -> list[str]:
        if not self.call_log.exists():
            return []
        return self.call_log.read_text(encoding="utf-8").splitlines()

    def _run_bash(
        self, script: str, *, extra_env: dict[str, str] | None = None
    ) -> subprocess.CompletedProcess[str]:
        bash = _require_bash(self)
        env = {
            "PATH": str(self.fake_bin),
            "HOME": self.root.as_posix(),
            "FAKE_BIN": self.fake_bin.as_posix(),
            "FAKE_HOST_PYTHON": Path(sys.executable).as_posix(),
            "FAKE_BREW_LOG": self.brew_log.as_posix(),
            "FAKE_CALL_LOG": self.call_log.as_posix(),
            "FAKE_INSTALLED_DIR": self.installed_dir.as_posix(),
            "FAKE_KRB5_PREFIX": self.krb5_prefix.as_posix(),
            "FAKE_PYTHON_PREFIX": self.python_prefix.as_posix(),
            "FAKE_PYTHON_PREFIX_HOST": str(self.python_prefix),
            "FAKE_PYTHON_STAGING": str(self.staging),
            "FAKE_MISSING_PREFIX": self.missing_prefix.as_posix(),
            "AGENT_TEMPDIRECTORY": self.agent_temp.as_posix(),
        }
        if os.name == "nt":
            for key in ("SYSTEMROOT", "WINDIR", "TEMP", "TMP"):
                if key in os.environ:
                    env[key] = os.environ[key]
        if extra_env:
            env.update(extra_env)
        wrapped = (
            'if command -v cygpath >/dev/null 2>&1; then\n'
            '  FAKE_KRB5_PREFIX="$(cygpath -u "${FAKE_KRB5_PREFIX:?}")"\n'
            '  FAKE_PYTHON_PREFIX="$(cygpath -u "${FAKE_PYTHON_PREFIX:?}")"\n'
            '  FAKE_MISSING_PREFIX="$(cygpath -u "${FAKE_MISSING_PREFIX:?}")"\n'
            '  AGENT_TEMPDIRECTORY="$(cygpath -u "${AGENT_TEMPDIRECTORY:?}")"\n'
            '  PATH="$(cygpath -u "${FAKE_BIN:?}")"\n'
            'else\n'
            '  PATH="${FAKE_BIN:?}"\n'
            'fi\n'
            'export PATH FAKE_KRB5_PREFIX FAKE_PYTHON_PREFIX FAKE_MISSING_PREFIX AGENT_TEMPDIRECTORY\n'
            + script
        )
        return subprocess.run(
            [bash, "--noprofile", "--norc", "-c", wrapped],
            cwd=self.workspace,
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
        )


@unittest.skipIf(os.name == "nt", "requires POSIX symlinks")
class AcesJobCleanupTests(_IsolatedBashTestCase):
    def _stage_disconnect(self) -> None:
        for name in ("disconnect.sh", "process-lib.sh"):
            shutil.copyfile(HERE / "vpn" / name, self.workspace / name)

    def test_restores_only_the_job_openssl_change_after_failed_prep(self) -> None:
        scripts = self.workspace / ".pipeline" / "scripts"
        shutil.copyfile(HERE / "prepare-macos-aces.sh", scripts / "prepare-macos-aces.sh")
        for tool in ("dirname", "ls", "ln", "readlink", "rm", "uname"):
            (self.fake_bin / tool).symlink_to(shutil.which(tool))
        for tool in ("sw_vers", "xcode-select"):
            _write_exec(self.fake_bin / tool, "#!/bin/bash\nexit 0\n")
        _write_exec(
            self.fake_bin / "brew",
            '#!/bin/bash\nif [[ "$*" == "--prefix openssl@3" ]]; then\n'
            '  printf "%s\\n" "$FAKE_SSL3"\n'
            'elif [[ "$*" != "list --versions "* ]]; then\n'
            '  exit 1\n'
            'fi\n',
        )
        opt = self.root / "opt"
        opt.mkdir()
        ssl3 = opt / "openssl@3"
        (ssl3 / "lib").mkdir(parents=True)
        (ssl3 / "lib" / "libssl.dylib").touch()
        alias = opt / "openssl"
        (opt / "openssl@4").mkdir()
        command = "bash .pipeline/scripts/prepare-macos-aces.sh"
        restore = f"{command} --restore-openssl"
        for original, intervening, expected in (
            ("openssl@4", None, "openssl@4"),
            (None, None, None),
            ("openssl@3", None, "openssl@3"),
            ("openssl@4", "other", "other"),
        ):
            with self.subTest(original=original, intervening=intervening):
                alias.unlink(missing_ok=True)
                if original is not None:
                    alias.symlink_to(original)
                prep = self._run_bash(command, extra_env={"FAKE_SSL3": ssl3.as_posix()})
                self.assertEqual(prep.returncode, 127, prep.stdout + prep.stderr)
                self.assertIn("python3.13", prep.stderr)
                self.assertEqual(alias.resolve(), ssl3)
                if intervening:
                    alias.unlink()
                    alias.symlink_to(intervening)
                for _ in range(2):
                    cleanup = self._run_bash(restore)
                    self.assertEqual(cleanup.returncode, 0, cleanup.stdout + cleanup.stderr)
                    self.assertEqual(os.readlink(alias) if alias.is_symlink() else None, expected)
                    self.assertFalse((self.agent_temp / "aces-openssl-link").exists())

    def test_disconnect_reports_failed_client_directory_removal(self) -> None:
        self._stage_disconnect()
        key_dir = self.agent_temp / "vpn-client"
        _write_exec(
            self.fake_bin / "sudo",
            '#!/bin/bash\ncase "$1" in\n'
            '  find) exit 0 ;;\n'
            '  rm) [[ "${DENY_REMOVE:-}" != 1 ]] && exec /bin/rm "${@:2}" ;;\n'
            '  *) exit 2 ;;\nesac\n',
        )
        env = {"VPN_KEY_DIR": key_dir.as_posix()}
        no_state = self._run_bash("bash ./disconnect.sh", extra_env=env)
        self.assertEqual(no_state.returncode, 0, no_state.stdout + no_state.stderr)
        key_dir.mkdir()
        denied = self._run_bash("bash ./disconnect.sh", extra_env={**env, "DENY_REMOVE": "1"})
        self.assertEqual(denied.returncode, 1, denied.stdout + denied.stderr)
        self.assertIn("Could not remove the VPN client directory", denied.stderr)
        self.assertNotIn("key material removed", denied.stdout)
        self.assertTrue(key_dir.is_dir())
        cleanup = self._run_bash("bash ./disconnect.sh", extra_env=env)
        self.assertEqual(cleanup.returncode, 0, cleanup.stdout + cleanup.stderr)
        self.assertFalse(key_dir.exists())

    def test_disconnect_checks_that_openvpn_stopped_before_reporting_success(self) -> None:
        self._stage_disconnect()
        key_dir = self.agent_temp / "vpn-client"
        _write_exec(self.fake_bin / "cat", "#!/bin/bash\nexit 1\n")
        (self.fake_bin / "python3").symlink_to(sys.executable)
        _write_exec(
            self.fake_bin / "sleep",
            '#!/bin/bash\nprintf "sleep %s\\n" "$*" >> "${FAKE_CALL_LOG:?}"\n',
        )
        _write_exec(
            self.fake_bin / "ps",
            '#!/bin/bash\n[[ "$*" == "-ww -p 4321 -o stat= -o uid= -o lstart= -o command=" ]] || exit 2\n'
            'case "${DAEMON:?}" in\n'
            '  gone) exit 1 ;;\n'
            '  zombie) printf "Z 0 Thu Dec 17 10:00:00 2026 openvpn\\n"; exit 0 ;;\n'
            '  probe-error) echo "cannot inspect processes" >&2; exit 1 ;;\n'
            '  probe-error-zero) echo "Failure calling sysctl" >&2; exit 0 ;;\n'
            '  probe-hung) exec /bin/sleep 30 ;;\n'
            'esac\n'
            'last=""\n'
            'if [[ -f "${FAKE_CALL_LOG}" ]]; then\n'
            '  while IFS= read -r line; do\n'
            '    case "$line" in kill*|sleep*) last="$line" ;; esac\n'
            '    case "$line" in "kill -KILL 4321") forced=1 ;; esac\n'
            '  done < "${FAKE_CALL_LOG}"\n'
            'fi\n'
            '[[ "$DAEMON" == term && "$last" == "kill -TERM 4321" ]] && exit 1\n'
            '[[ "$DAEMON" == delayed-kill && "${forced:-}" == 1 && "$last" == "sleep 1" ]] && exit 1\n'
            'if [[ "$DAEMON" == reused ]]; then\n'
            '  printf "S 0 Thu Dec 17 10:01:00 2026 /usr/bin/other\\n"; exit 0\n'
            'fi\n'
            'uid=0; start="10:00:00"; dir="$VPN_KEY_DIR"; log="$dir/openvpn.log"\n'
            '[[ "$DAEMON" == reused-after-term && -n "$last" ]] && start="10:01:00"\n'
            '[[ "$DAEMON" == nonroot ]] && uid=501\n'
            '[[ "$DAEMON" == other-job ]] && dir="$dir-other"\n'
            '[[ "$DAEMON" == other-log ]] && log="$dir/other.log"\n'
            'printf "S %s Thu Dec 17 %s 2026 /bin/openvpn --config %s/mssql-rs.ovpn --daemon mssql-rs-vpn --writepid %s/openvpn.pid --log %s\\n" "$uid" "$start" "$dir" "$dir" "$log"\n',
        )
        _write_exec(
            self.fake_bin / "sudo",
            '#!/bin/bash\n[[ "$1" != -n ]] || shift\ncase "$1" in\n'
            '  cat) [[ "${DENY_PID_READ:-}" != 1 ]] && exec /bin/cat "$2" ;;\n'
            '  kill) printf "%s\\n" "$*" >> "${FAKE_CALL_LOG:?}"\n'
            '        [[ "${DAEMON:?}" != denied ]] ;;\n'
            '  find) exit 0 ;;\n'
            '  rm) exec /bin/rm "${@:2}" ;;\n'
            '  *) exit 2 ;;\nesac\n',
        )
        term = "kill -TERM 4321"
        force = "kill -KILL 4321"
        term_wait = ["sleep 1"] * 10
        kill_wait = ["sleep 1"] * 5
        still_running = "OpenVPN is still running"
        mismatch = "PID no longer matches the recorded OpenVPN process"
        key_dir.mkdir()
        (key_dir / "openvpn.pid").write_text("4321\n", encoding="utf-8")
        record = '. ./process-lib.sh; vpn_record_identity "$VPN_KEY_DIR"'
        env = {"VPN_KEY_DIR": key_dir.as_posix()}
        unrelated = self._run_bash(record, extra_env={**env, "DAEMON": "reused"})
        self.assertEqual(unrelated.returncode, 1, unrelated.stdout + unrelated.stderr)
        identity_path = key_dir / "openvpn.identity"
        self.assertFalse(identity_path.exists())
        launch = self._run_bash(record, extra_env={**env, "DAEMON": "survives"})
        self.assertEqual(launch.returncode, 0, launch.stdout + launch.stderr)
        identity = identity_path.read_text(encoding="utf-8")
        self.assertEqual(
            identity,
            f"4321 0 Thu Dec 17 10:00:00 2026 /bin/openvpn --config {key_dir.as_posix()}/mssql-rs.ovpn "
            f"--daemon mssql-rs-vpn --writepid {key_dir.as_posix()}/openvpn.pid "
            f"--log {key_dir.as_posix()}/openvpn.log\n",
        )
        shutil.rmtree(key_dir)
        for contents, deny_read, daemon, diagnostic, expected_calls in (
            ("4321\n", "0", "gone", "", []),
            ("4321\n", "0", "zombie", "", []),
            ("4321\n", "0", "term", "", [term]),
            ("4321\n", "0", "delayed-kill", "", [term, *term_wait, force, "sleep 1"]),
            ("4321\n", "0", "survives", still_running, [term, *term_wait, force, *kill_wait]),
            ("4321\n", "0", "denied", still_running, [term, *term_wait, force, *kill_wait]),
            ("4321\n", "0", "probe-error", "Could not check the OpenVPN process", []),
            ("4321\n", "0", "probe-error-zero", "Could not check the OpenVPN process", []),
            ("4321\n", "0", "probe-hung", "Could not check the OpenVPN process", []),
            ("4321\n", "0", "reused", mismatch, []),
            ("4321\n", "0", "reused-after-term", mismatch, [term]),
            ("4321\n", "0", "missing:term", "", [term]),
            ("4321\n", "0", "missing:delayed-kill", "", [term, *term_wait, force, "sleep 1"]),
            ("4321\n", "0", "missing:gone", "", []),
            ("4321\n", "0", "missing:reused", "Cannot verify OpenVPN belongs to this job", []),
            ("4321\n", "0", "missing:nonroot", "Cannot verify OpenVPN belongs to this job", []),
            ("4321\n", "0", "missing:other-job", "Cannot verify OpenVPN belongs to this job", []),
            ("4321\n", "0", "missing:other-log", "Cannot verify OpenVPN belongs to this job", []),
            ("4321\n", "0", "missing:reused-after-term", mismatch, [term]),
            ("4321\n", "0", "missing:probe-error", "Could not check the OpenVPN process", []),
            ("4321\n", "1", "term", "OpenVPN may still be running", []),
            ("", "0", "term", "OpenVPN may still be running", []),
            ("0\n", "0", "term", "OpenVPN may still be running", []),
        ):
            with self.subTest(contents=contents, deny_read=deny_read, daemon=daemon):
                self.call_log.unlink(missing_ok=True)
                key_dir.mkdir()
                (key_dir / "openvpn.pid").write_text(contents, encoding="utf-8")
                if not daemon.startswith("missing:"):
                    identity_path.write_text(identity, encoding="utf-8")
                result = self._run_bash(
                    "bash ./disconnect.sh",
                    extra_env={
                        "VPN_KEY_DIR": key_dir.as_posix(),
                        "DENY_PID_READ": deny_read,
                        "DAEMON": daemon.removeprefix("missing:"),
                    },
                )
                self.assertFalse(key_dir.exists())
                self.assertEqual(result.returncode, 1 if diagnostic else 0, result.stdout + result.stderr)
                self.assertEqual(self._read_call_log(), expected_calls)
                if diagnostic:
                    self.assertIn(diagnostic, result.stderr)
                    self.assertNotIn("key material removed", result.stdout)
                else:
                    self.assertIn("key material removed", result.stdout)

    def test_tunnelblick_digest_mismatch_stops_before_mount(self) -> None:
        script = (HERE / "vpn" / "connect.sh").read_text(encoding="utf-8")
        fallback = script.split('if [ -z "${openvpn_bin}" ]', 1)[1].split(
            '"${openvpn_bin}" --version', 1
        )[0]
        _write_exec(self.fake_bin / "curl", "#!/bin/bash\nexit 0\n")
        _write_exec(
            self.fake_bin / "shasum",
            '#!/bin/bash\n[[ "$*" == "-a 256 -c -" ]] || exit 2\n'
            'IFS= read -r line\nprintf "checked %s\\n" "$line" >> "${FAKE_CALL_LOG:?}"\n'
            'exit 1\n',
        )
        _write_exec(
            self.fake_bin / "hdiutil",
            '#!/bin/bash\nprintf "mounted\\n" >> "${FAKE_CALL_LOG:?}"\n',
        )
        result = self._run_bash(
            'set -euo pipefail\nopenvpn_bin=""\nif [ -z "${openvpn_bin}" ]' + fallback,
            extra_env={
                "VPN_KEY_DIR": self.agent_temp.as_posix(),
                "TUNNELBLICK_URL": "https://example.invalid/Tunnelblick.dmg",
            },
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("disk image failed SHA-256 verification", result.stderr)
        self.assertEqual(
            self._read_call_log(),
            ["checked 403b0e9bb110dd9ce3251d8921cb81751e195623e6b579847b1db6fbb2e44031  Tunnelblick.dmg"],
        )


class EnsureMacosBrewPkgTests(_IsolatedBashTestCase):
    def test_formula_mode_hit_miss_and_failure(self) -> None:
        with self.subTest("preinstalled formula skips brew install"):
            self._mark_installed("krb5")
            res = self._run_bash("bash .pipeline/scripts/ensure-macos-brew-pkg.sh krb5")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(self._read_brew_log(), ["brew|||list --versions krb5"])

        with self.subTest("missing formula installs with no-auto-update and no-upgrade"):
            self.brew_log.unlink(missing_ok=True)
            (self.installed_dir / "krb5").unlink()
            res = self._run_bash("bash .pipeline/scripts/ensure-macos-brew-pkg.sh krb5")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(
                self._read_brew_log(),
                ["brew|||list --versions krb5", "brew|1|1|install krb5"],
            )

        with self.subTest("failing brew install fails closed"):
            self.brew_log.unlink(missing_ok=True)
            (self.installed_dir / "krb5").unlink()
            res = self._run_bash(
                "bash .pipeline/scripts/ensure-macos-brew-pkg.sh krb5",
                extra_env={"FAKE_INSTALL_FAIL": "krb5"},
            )
            self.assertNotEqual(res.returncode, 0)

    def test_command_mode_hit_miss_and_failure(self) -> None:
        with self.subTest("preinstalled command skips brew completely"):
            _write_exec(self.fake_bin / "cmake", FAKE_CMAKE)
            res = self._run_bash(
                "bash .pipeline/scripts/ensure-macos-brew-pkg.sh --command cmake cmake"
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(self._read_brew_log(), [])

        with self.subTest("missing command installs formula with no-upgrade env"):
            (self.fake_bin / "cmake").unlink()
            res = self._run_bash(
                "bash .pipeline/scripts/ensure-macos-brew-pkg.sh --command cmake cmake"
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(self._read_brew_log(), ["brew|1|1|install cmake"])

        with self.subTest("failing install fails closed"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_bash(
                "bash .pipeline/scripts/ensure-macos-brew-pkg.sh --command cmake cmake",
                extra_env={"FAKE_INSTALL_FAIL": "cmake"},
            )
            self.assertNotEqual(res.returncode, 0)

    def test_invalid_arguments_exit_2_without_calling_brew(self) -> None:
        bad_invocations = [
            "",
            "--unknown krb5",
            "--command",
            "--command -v krb5",
            "-- --force",
            "krb5 unixodbc",
            "'bad;formula'",
        ]
        for args in bad_invocations:
            with self.subTest(args=args):
                self.brew_log.unlink(missing_ok=True)
                res = self._run_bash(
                    f"bash .pipeline/scripts/ensure-macos-brew-pkg.sh {args}"
                )
                self.assertEqual(res.returncode, 2, res.stdout + res.stderr)
                self.assertEqual(self._read_brew_log(), [])


class InstallDependenciesMacosFallbackTests(_IsolatedBashTestCase):
    def _stage_brew_python(self, *, preinstalled: bool = False) -> None:
        _write_exec(self.staging / "brew_python", FAKE_BREW_PYTHON)
        _write_exec(self.staging / "brew_pip", FAKE_BREW_PIP_PEP668)
        _write_exec(self.staging / "venv_python", FAKE_VENV_PYTHON)
        _write_exec(self.staging / "venv_pip", FAKE_VENV_PIP)
        if preinstalled:
            for subdir, py_name, pip_name in (
                ("bin", "python3", "pip3"),
                ("libexec/bin", "python", "pip"),
            ):
                _write_exec(self.python_prefix / subdir / py_name, FAKE_BREW_PYTHON)
                _write_exec(self.python_prefix / subdir / pip_name, FAKE_BREW_PIP_PEP668)
            self._mark_installed("python")

    def test_reuses_preinstalled_python_and_krb5_without_brew_install(self) -> None:
        _write_exec(self.fake_bin / "python", FAKE_SYSTEM_PYTHON)
        _write_exec(self.fake_bin / "pip", FAKE_SYSTEM_PIP)
        self._mark_installed("krb5")

        res = self._run_bash(_extract_install_macos_deps_script())
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self._read_brew_log(),
            ["brew|||list --versions krb5", "brew|||--prefix krb5"],
        )
        out_lines = res.stdout.splitlines()
        self.assertIn("/fake/system/python/prefix", out_lines)
        ldflags = [l for l in out_lines if l.startswith("##vso[task.setvariable variable=LDFLAGS]")]
        cppflags = [l for l in out_lines if l.startswith("##vso[task.setvariable variable=CPPFLAGS]")]
        pkgconfig = [
            l for l in out_lines if l.startswith("##vso[task.setvariable variable=PKG_CONFIG_PATH]")
        ]
        path_lines = [l for l in out_lines if l.startswith("##vso[task.setvariable variable=PATH]")]
        self.assertEqual(len(ldflags), 1)
        self.assertEqual(len(cppflags), 1)
        self.assertEqual(len(pkgconfig), 1)
        self.assertEqual(len(path_lines), 1)
        self.assertTrue(ldflags[0].endswith(f"/{self.krb5_prefix.name}/lib"), ldflags[0])
        self.assertTrue(cppflags[0].endswith(f"/{self.krb5_prefix.name}/include"), cppflags[0])
        self.assertTrue(
            pkgconfig[0].endswith(f"/{self.krb5_prefix.name}/lib/pkgconfig"), pkgconfig[0]
        )
        parts = path_lines[0].split("]", 1)[1].split(":")
        self.assertEqual(len(parts), 2, path_lines[0])
        self.assertTrue(parts[0].endswith(f"/{self.krb5_prefix.name}/bin"), path_lines[0])
        self.assertTrue(parts[1].endswith(f"/{self.fake_bin.name}"), path_lines[0])
        calls = self._read_call_log()
        self.assertLess(calls.index("install-rustup"), calls.index("ensure-rust-toolchain"))

    def test_preserves_existing_python_home(self) -> None:
        _write_exec(self.fake_bin / "python", FAKE_SYSTEM_PYTHON)
        _write_exec(self.fake_bin / "pip", FAKE_SYSTEM_PIP)
        self._mark_installed("krb5")

        res = self._run_bash(
            _extract_install_macos_deps_script(),
            extra_env={"PYTHON_HOME": "/preset/python/home"},
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("/preset/python/home", res.stdout.splitlines())
        self.assertNotIn("/fake/system/python/prefix", res.stdout.splitlines())

    def test_missing_python_uses_pep668_safe_venv_and_exports_path(self) -> None:
        self._stage_brew_python(preinstalled=False)
        self._mark_installed("krb5")
        ready_flag = self.root / "python-ready"

        res = self._run_bash(
            _extract_install_macos_deps_script(),
            extra_env={
                "FAKE_PYTHON_STAGING": self.staging.as_posix(),
                "FAKE_PYTHON_READY_FLAG": ready_flag.as_posix(),
            },
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertFalse((self.fake_bin / "python").exists())
        self.assertFalse((self.fake_bin / "pip").exists())
        self.assertEqual(
            self._read_brew_log(),
            [
                "brew|||list --versions python",
                "brew|1|1|install python",
                "brew|||--prefix python",
                "brew|||list --versions krb5",
                "brew|||--prefix krb5",
            ],
        )
        calls = self._read_call_log()
        self.assertIn("venv-pip|install pipenv", calls)
        self.assertFalse(any(c.startswith("brew-pip|") for c in calls), calls)

        path_lines = [
            l for l in res.stdout.splitlines() if l.startswith("##vso[task.setvariable variable=PATH]")
        ]
        self.assertEqual(len(path_lines), 1)
        parts = path_lines[0].split("]", 1)[1].split(":")
        self.assertEqual(len(parts), 3, path_lines[0])
        self.assertTrue(parts[0].endswith(f"/{self.krb5_prefix.name}/bin"), path_lines[0])
        self.assertTrue(parts[1].endswith("/macos-python-venv/bin"), path_lines[0])
        self.assertTrue(parts[2].endswith(f"/{self.fake_bin.name}"), path_lines[0])

    def test_on_path_externally_managed_python_isolates_in_venv_and_exports_path(
        self,
    ) -> None:
        # Homebrew's PEP 668 Python is already on PATH before the step runs.
        self._stage_brew_python(preinstalled=False)
        _write_exec(self.fake_bin / "python", FAKE_BREW_PYTHON)
        _write_exec(self.fake_bin / "pip", FAKE_BREW_PIP_PEP668)
        self._mark_installed("krb5")

        res = self._run_bash(_extract_install_macos_deps_script())
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self._read_brew_log(),
            ["brew|||list --versions krb5", "brew|||--prefix krb5"],
        )
        calls = self._read_call_log()
        self.assertIn("venv-pip|install pipenv", calls)
        self.assertFalse(any(c.startswith("brew-pip|") for c in calls), calls)

        path_lines = [
            l for l in res.stdout.splitlines() if l.startswith("##vso[task.setvariable variable=PATH]")
        ]
        self.assertEqual(len(path_lines), 1)
        parts = path_lines[0].split("]", 1)[1].split(":")
        self.assertEqual(len(parts), 3, path_lines[0])
        self.assertTrue(parts[0].endswith(f"/{self.krb5_prefix.name}/bin"), path_lines[0])
        self.assertTrue(parts[1].endswith("/macos-python-venv/bin"), path_lines[0])
        self.assertTrue(parts[2].endswith(f"/{self.fake_bin.name}"), path_lines[0])

    def test_preinstalled_brew_python_off_path_uses_venv_without_reinstalling(self) -> None:
        self._stage_brew_python(preinstalled=True)
        self._mark_installed("krb5")

        res = self._run_bash(_extract_install_macos_deps_script())
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self._read_brew_log(),
            [
                "brew|||list --versions python",
                "brew|||--prefix python",
                "brew|||list --versions krb5",
                "brew|||--prefix krb5",
            ],
        )
        self.assertIn("venv-pip|install pipenv", self._read_call_log())

    def test_fails_closed_on_python_or_krb5_prefix_and_install_errors(self) -> None:
        script = _extract_install_macos_deps_script()

        with self.subTest("brew --prefix python fails"):
            self._mark_installed("python")
            self._mark_installed("krb5")
            res = self._run_bash(script, extra_env={"FAKE_PREFIX_FAIL": "python"})
            self.assertNotEqual(res.returncode, 0)
            self.assertNotIn("##vso[task.setvariable", res.stdout)

        with self.subTest("brew --prefix python lacks executable"):
            self.brew_log.unlink(missing_ok=True)
            self._mark_installed("python")
            self._mark_installed("krb5")
            res = self._run_bash(
                script, extra_env={"FAKE_PYTHON_PREFIX": self.missing_prefix.as_posix()}
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("Homebrew python executable not found", res.stderr)
            self.assertNotIn("##vso[task.setvariable", res.stdout)

        (self.installed_dir / "python").unlink(missing_ok=True)
        (self.installed_dir / "krb5").unlink(missing_ok=True)
        _write_exec(self.fake_bin / "python", FAKE_SYSTEM_PYTHON)
        _write_exec(self.fake_bin / "pip", FAKE_SYSTEM_PIP)

        with self.subTest("brew install krb5 fails"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_bash(script, extra_env={"FAKE_INSTALL_FAIL": "krb5"})
            self.assertNotEqual(res.returncode, 0)
            self.assertNotIn("##vso[task.setvariable", res.stdout)
            self.assertNotIn("install-rustup", self._read_call_log())

        self._mark_installed("krb5")
        with self.subTest("brew --prefix krb5 fails"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_bash(script, extra_env={"FAKE_PREFIX_FAIL": "krb5"})
            self.assertNotEqual(res.returncode, 0)
            self.assertNotIn("##vso[task.setvariable", res.stdout)

        with self.subTest("brew --prefix krb5 directory missing"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_bash(
                script, extra_env={"FAKE_KRB5_PREFIX": self.missing_prefix.as_posix()}
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("Homebrew krb5 prefix not found", res.stderr)
            self.assertNotIn("##vso[task.setvariable", res.stdout)


if __name__ == "__main__":
    unittest.main()
