# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Static audit and live Bash behavioral tests for macOS Homebrew guards.

Runs under `python3 -m unittest discover -s .pipeline/scripts -p 'test_*.py' -v`
in Build_Linux using Python stdlib only.
"""

from __future__ import annotations

import dataclasses
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
PIPELINE_DIR = REPO_ROOT / ".pipeline"
BASH = shutil.which("bash")

FORBIDDEN_BREW_SUBCOMMANDS = frozenset(
    {"uninstall", "remove", "rm", "upgrade", "reinstall", "update"}
)
REQUIRED_BREW_ENV = (
    ("HOMEBREW_NO_AUTO_UPDATE", "1"),
    ("HOMEBREW_NO_INSTALL_UPGRADE", "1"),
)

_SCRIPT_KEY_RE = re.compile(
    r"^(?P<indent>[ \t]*)(?P<dash>-\s+)?(?P<key>script|bash|inlineScript):(?P<rest>.*)$"
)
_DISPLAY_NAME_RE = re.compile(
    r"^(?P<indent>[ \t]*)(?P<dash>-\s+)?displayName:\s*(?P<value>.+?)\s*$"
)
_BLOCK_SCALAR_RE = re.compile(r"^[|>][+-]?(\d+)?(?:\s+#.*)?$")
_ENV_ASSIGN_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$")

EXPECTED_PIPELINE_BREW_INSTALLS = frozenset(
    {
        (".pipeline/templates/build-template.yml", "cmake"),
        (".pipeline/templates/install-dependencies.yml", "python"),
        (".pipeline/templates/install-dependencies.yml", "krb5"),
        (".pipeline/templates/test-mssql-python-macos-template.yml", "cmake"),
        (".pipeline/templates/validation-stages.yml", "cmake"),
        (".pipeline/templates/validation-stages.yml", "unixodbc"),
    }
)


@dataclasses.dataclass(frozen=True)
class ScriptBlock:
    rel_path: str
    display_name: str | None
    start_line: int
    text: str


@dataclasses.dataclass(frozen=True)
class BrewAuditResult:
    discovered_installs: list[tuple[str, str]]
    violations: list[str]


def _require_bash(test: unittest.TestCase) -> str:
    if BASH is None:
        if sys.platform.startswith("linux"):
            test.fail("Bash is required on Linux CI to verify macOS brew guard scripts")
        test.skipTest("Bash is required")
    return BASH


def _unquote_yaml_scalar(raw: str) -> str:
    value = raw.strip()
    if len(value) >= 2 and value[0] == "'" and value[-1] == "'":
        return value[1:-1].replace("''", "'")
    if len(value) >= 2 and value[0] == '"' and value[-1] == '"':
        return value[1:-1].replace('\\"', '"').replace("\\\\", "\\")
    return value


def _find_step_display_name(
    lines: list[str], step_line_idx: int, step_key_col: int, block_end_idx: int
) -> str | None:
    # Only search backward when `step_line_idx` is not itself the `- ` start of the step.
    if not lines[step_line_idx].lstrip(" ").startswith("- "):
        for idx in range(step_line_idx - 1, -1, -1):
            line = lines[idx]
            stripped = line.lstrip(" ")
            if not stripped or stripped.startswith("#"):
                continue
            indent = len(line) - len(stripped)
            if indent < step_key_col and not (
                stripped.startswith("- ") and indent + 2 == step_key_col
            ):
                break
            m = _DISPLAY_NAME_RE.match(line)
            if m and (
                len(m.group("indent"))
                + (len(m.group("dash")) if m.group("dash") else 0)
                == step_key_col
            ):
                return _unquote_yaml_scalar(m.group("value"))
            if stripped.startswith("- ") and indent < step_key_col:
                break

    for idx in range(block_end_idx, len(lines)):
        line = lines[idx]
        stripped = line.lstrip(" ")
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(stripped)
        if indent < step_key_col or (
            stripped.startswith("- ") and indent <= step_key_col
        ):
            break
        if indent == step_key_col:
            m = _DISPLAY_NAME_RE.match(line)
            if m and not m.group("dash"):
                return _unquote_yaml_scalar(m.group("value"))
    return None


def extract_yaml_script_blocks(path: Path, root: Path) -> list[ScriptBlock]:
    rel_path = path.relative_to(root).as_posix()
    lines = path.read_text(encoding="utf-8").splitlines()
    blocks: list[ScriptBlock] = []
    i = 0
    while i < len(lines):
        line = lines[i]
        stripped = line.lstrip(" \t")
        if not stripped or stripped.startswith("#"):
            i += 1
            continue
        m = _SCRIPT_KEY_RE.match(line)
        if not m:
            i += 1
            continue
        key_col = m.start("key")
        rest = m.group("rest").strip()
        if not rest or rest.startswith("#"):
            i += 1
            continue

        block_match = _BLOCK_SCALAR_RE.match(rest)
        if block_match:
            explicit_indent = (
                int(block_match.group(1)) if block_match.group(1) is not None else None
            )
            start_line = i + 2
            content_lines: list[str] = []
            block_indent: int | None = (
                key_col + explicit_indent if explicit_indent is not None else None
            )
            j = i + 1
            while j < len(lines):
                cand = lines[j]
                if not cand.strip():
                    content_lines.append("")
                    j += 1
                    continue
                cand_indent = len(cand) - len(cand.lstrip(" "))
                if block_indent is None:
                    if cand_indent <= key_col:
                        break
                    block_indent = cand_indent
                if cand_indent < block_indent:
                    break
                content_lines.append(cand[block_indent:])
                j += 1
            while content_lines and content_lines[-1] == "":
                content_lines.pop()
            display_name = _find_step_display_name(lines, i, key_col, j)
            blocks.append(
                ScriptBlock(
                    rel_path=rel_path,
                    display_name=display_name,
                    start_line=start_line,
                    text="\n".join(content_lines) + "\n",
                )
            )
            i = j
            continue

        display_name = _find_step_display_name(lines, i, key_col, i + 1)
        blocks.append(
            ScriptBlock(
                rel_path=rel_path,
                display_name=display_name,
                start_line=i + 1,
                text=_unquote_yaml_scalar(rest) + "\n",
            )
        )
        i += 1
    return blocks


def _join_logical_lines(script_text: str, start_line: int) -> list[tuple[int, str]]:
    logical: list[tuple[int, str]] = []
    cur_start: int | None = None
    buf: list[str] = []
    for offset, raw in enumerate(script_text.splitlines()):
        line_no = start_line + offset
        if cur_start is None:
            cur_start = line_no
        if raw.endswith("\\") and not raw.endswith("\\\\"):
            buf.append(raw[:-1])
            continue
        buf.append(raw)
        logical.append((cur_start, "".join(buf)))
        cur_start = None
        buf = []
    if cur_start is not None:
        logical.append((cur_start, "".join(buf)))
    return logical


def _strip_shell_comment(line: str) -> str:
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and not in_single:
            escaped = True
            continue
        if ch == "'" and not in_double:
            in_single = not in_single
            continue
        if ch == '"' and not in_single:
            in_double = not in_double
            continue
        if ch == "#" and not in_single and not in_double:
            if idx == 0 or line[idx - 1].isspace() or line[idx - 1] in ";|&(":
                return line[:idx]
    return line


def _split_shell_segments(line: str) -> list[tuple[str, str]]:
    """Split a comment-free shell line into `(leading_op, segment_text)` pairs."""
    segments: list[tuple[str, str]] = []
    in_single = False
    in_double = False
    escaped = False
    paren_depth = 0
    buf: list[str] = []
    leading_op = ""
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if escaped:
            buf.append(ch)
            escaped = False
            i += 1
            continue
        if ch == "\\" and not in_single:
            buf.append(ch)
            escaped = True
            i += 1
            continue
        if ch == "'" and not in_double:
            in_single = not in_single
            buf.append(ch)
            i += 1
            continue
        if ch == '"' and not in_single:
            in_double = not in_double
            buf.append(ch)
            i += 1
            continue
        if not in_single and not in_double:
            if ch == "$" and i + 1 < n and line[i + 1] == "(":
                paren_depth += 1
                buf.append("$(")
                i += 2
                continue
            if ch == ")" and paren_depth > 0:
                paren_depth -= 1
                buf.append(ch)
                i += 1
                continue
            if paren_depth == 0:
                two = line[i : i + 2]
                if two in ("&&", "||"):
                    seg = "".join(buf).strip()
                    if seg:
                        segments.append((leading_op, seg))
                    buf = []
                    leading_op = two
                    i += 2
                    continue
                if ch in (";", "|"):
                    seg = "".join(buf).strip()
                    if seg:
                        segments.append((leading_op, seg))
                    buf = []
                    leading_op = ch
                    i += 1
                    continue
        buf.append(ch)
        i += 1
    seg = "".join(buf).strip()
    if seg:
        segments.append((leading_op, seg))
    return segments


def _extract_command_substitutions(text: str) -> list[str]:
    subs: list[str] = []
    in_single = False
    escaped = False
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if escaped:
            escaped = False
            i += 1
            continue
        if ch == "\\" and not in_single:
            escaped = True
            i += 1
            continue
        if ch == "'":
            in_single = not in_single
            i += 1
            continue
        if not in_single and ch == "$" and i + 1 < n and text[i + 1] == "(":
            depth = 1
            j = i + 2
            sub_single = False
            sub_double = False
            sub_escaped = False
            while j < n and depth > 0:
                c = text[j]
                if sub_escaped:
                    sub_escaped = False
                elif c == "\\" and not sub_single:
                    sub_escaped = True
                elif c == "'" and not sub_double:
                    sub_single = not sub_single
                elif c == '"' and not sub_single:
                    sub_double = not sub_double
                elif not sub_single and not sub_double:
                    if c == "(":
                        depth += 1
                    elif c == ")":
                        depth -= 1
                j += 1
            if depth == 0:
                subs.append(text[i + 2 : j - 1])
                i = j
                continue
        if not in_single and ch == "`":
            j = i + 1
            while j < n and text[j] != "`":
                if text[j] == "\\":
                    j += 2
                    continue
                j += 1
            if j < n:
                subs.append(text[i + 1 : j])
                i = j + 1
                continue
        i += 1
    return subs


def _tokenize_simple_command(segment: str) -> list[str]:
    cleaned = segment.strip()
    while cleaned.startswith("(") and cleaned.endswith(")"):
        cleaned = cleaned[1:-1].strip()
    cleaned = cleaned.lstrip("(").rstrip(")").strip()
    try:
        tokens = shlex.split(cleaned, comments=False, posix=True)
    except ValueError:
        tokens = cleaned.split()
    # Drop shell redirection tokens like >/dev/null, 2>&1, &>/dev/null.
    result: list[str] = []
    skip_next = False
    for tok in tokens:
        if skip_next:
            skip_next = False
            continue
        if tok in (">", ">>", "<", "&>", "2>", "1>", "2>&1", ">&2"):
            if tok not in ("2>&1", ">&2"):
                skip_next = True
            continue
        if re.match(r"^(?:\d*>>?|\d*<|&>)\S+$", tok):
            continue
        result.append(tok)
    return result


def _is_brew_binary(token: str) -> bool:
    return token == "brew" or token.endswith("/brew")


def _unwrap_command_prefix(
    tokens: list[str], base_env: dict[str, str]
) -> tuple[list[str], dict[str, str]]:
    """Strip leading env assignments and shell execution wrappers.

    Preserves read-only `command -v` / `command -V` queries unchanged so
    existence checks and `command -v brew` probes are never treated as
    executing the named binary.
    """
    cmd_env = dict(base_env)
    idx = 0
    n = len(tokens)
    while idx < n:
        tok = tokens[idx]
        m = _ENV_ASSIGN_RE.match(tok)
        if m:
            cmd_env[m.group(1)] = m.group(2)
            idx += 1
            continue

        if tok == "env":
            idx += 1
            while idx < n:
                arg = tokens[idx]
                if arg == "--":
                    idx += 1
                    break
                if arg in ("-i", "--ignore-environment", "-"):
                    cmd_env.clear()
                    idx += 1
                    continue
                if arg in ("-u", "--unset") and idx + 1 < n:
                    cmd_env.pop(tokens[idx + 1], None)
                    idx += 2
                    continue
                if arg.startswith("--unset="):
                    cmd_env.pop(arg.split("=", 1)[1], None)
                    idx += 1
                    continue
                m2 = _ENV_ASSIGN_RE.match(arg)
                if m2:
                    cmd_env[m2.group(1)] = m2.group(2)
                    idx += 1
                    continue
                if arg.startswith("-"):
                    idx += 1
                    continue
                break
            continue

        if tok == "command":
            j = idx + 1
            is_query = False
            while j < n:
                arg = tokens[j]
                if arg == "--":
                    j += 1
                    break
                if arg.startswith("-") and len(arg) > 1:
                    if not arg.startswith("--") and any(
                        ch in ("v", "V") for ch in arg[1:]
                    ):
                        is_query = True
                        break
                    j += 1
                    continue
                break
            if is_query:
                break
            idx = j
            continue

        if tok == "exec":
            idx += 1
            while idx < n:
                arg = tokens[idx]
                if arg == "--":
                    idx += 1
                    break
                if arg == "-c":
                    cmd_env.clear()
                    idx += 1
                    continue
                if arg == "-a" and idx + 1 < n:
                    idx += 2
                    continue
                if arg.startswith("-") and len(arg) > 1:
                    idx += 1
                    continue
                break
            continue

        if tok in ("time", "nohup"):
            idx += 1
            while idx < n:
                arg = tokens[idx]
                if arg == "--":
                    idx += 1
                    break
                if arg.startswith("-") and len(arg) > 1:
                    idx += 1
                    continue
                break
            continue

        if tok == "nice":
            idx += 1
            while idx < n:
                arg = tokens[idx]
                if arg == "--":
                    idx += 1
                    break
                if arg in ("-n", "--adjustment") and idx + 1 < n:
                    idx += 2
                    continue
                if arg.startswith("-") and len(arg) > 1:
                    idx += 1
                    continue
                break
            continue

        if tok == "sudo":
            idx += 1
            while idx < n:
                arg = tokens[idx]
                if arg == "--":
                    idx += 1
                    break
                if (
                    arg in ("-u", "-g", "-C", "-h", "-p", "-r", "-t", "-U")
                    and idx + 1 < n
                ):
                    idx += 2
                    continue
                m2 = _ENV_ASSIGN_RE.match(arg)
                if m2:
                    cmd_env[m2.group(1)] = m2.group(2)
                    idx += 1
                    continue
                if arg.startswith("-") and len(arg) > 1:
                    idx += 1
                    continue
                break
            continue

        break

    return tokens[idx:], cmd_env


def _parse_existence_guard(tokens: list[str]) -> tuple[bool, set[str]] | None:
    """Return `(negated, guarded_packages)` if `tokens` is an existence check."""
    if not tokens:
        return None
    negated = False
    idx = 0
    while idx < len(tokens) and tokens[idx] == "!":
        negated = not negated
        idx += 1
    rest, _ = _unwrap_command_prefix(tokens[idx:], {})
    if not rest:
        return None

    # `command -v <cmd>` (including combined short flags like `command -pv <cmd>`)
    if rest[0] == "command" and any(
        t.startswith("-") and not t.startswith("--") and "v" in t[1:]
        for t in rest[1:]
    ):
        args = [t for t in rest[1:] if not t.startswith("-")]
        if len(args) == 1:
            cmd = args[0]
            guarded = {cmd}
            if cmd in ("python", "python3"):
                guarded.update({"python", "python3"})
            return (negated, guarded)
        return None

    # `brew [--quiet] list [--formula] --versions <pkg>...` or `brew ls ... --versions <pkg>...`
    if _is_brew_binary(rest[0]):
        sub_idx = 1
        while sub_idx < len(rest) and rest[sub_idx].startswith("-"):
            sub_idx += 1
        if sub_idx < len(rest) and rest[sub_idx] in ("list", "ls"):
            tail = rest[sub_idx + 1 :]
            if "--versions" in tail:
                pkgs = [t for t in tail if not t.startswith("-")]
                if pkgs:
                    return (negated, set(pkgs))
    return None


@dataclasses.dataclass
class _IfFrame:
    then_guards: set[str]
    else_guards: set[str]
    branch: str  # "cond", "then", "else"
    cond_clauses: list[tuple[str, tuple[bool, set[str]] | None]]


def _finalize_if_condition(frame: _IfFrame) -> None:
    clauses = frame.cond_clauses
    if not clauses or any(clause is None for _, clause in clauses):
        frame.then_guards = set()
        frame.else_guards = set()
        return

    ops = [op for op, _ in clauses[1:]]
    parsed = [clause for _, clause in clauses if clause is not None]

    # Single negated check or &&-chained negated checks guarantee absence in `then`.
    if all(neg for neg, _ in parsed) and all(op == "&&" for op in ops):
        frame.then_guards = set().union(*(pkgs for _, pkgs in parsed))
        frame.else_guards = set()
        return

    # Single positive check or ||-chained positive checks guarantee absence in `else`.
    if all(not neg for neg, _ in parsed) and all(op == "||" for op in ops):
        frame.then_guards = set()
        frame.else_guards = set().union(*(pkgs for _, pkgs in parsed))
        return

    frame.then_guards = set()
    frame.else_guards = set()


def _active_guards(if_stack: list[_IfFrame], or_guards: set[str]) -> set[str]:
    guarded = set(or_guards)
    for frame in if_stack:
        if frame.branch == "then":
            guarded.update(frame.then_guards)
        elif frame.branch == "else":
            guarded.update(frame.else_guards)
    return guarded


def audit_shell_script(
    script_text: str,
    source_label: str,
    rel_path: str,
    start_line: int = 1,
    inherited_guards: set[str] | None = None,
    inherited_env: dict[str, str] | None = None,
) -> BrewAuditResult:
    discovered_installs: list[tuple[str, str]] = []
    violations: list[str] = []
    exported_env: dict[str, str] = dict(inherited_env or {})
    if_stack: list[_IfFrame] = []

    for line_no, raw_line in _join_logical_lines(script_text, start_line):
        clean_line = _strip_shell_comment(raw_line).strip()
        if not clean_line:
            continue

        or_guards: set[str] = set()
        last_positive_guard: set[str] = set()

        for op, segment in _split_shell_segments(clean_line):
            if op == "||":
                or_guards = set(last_positive_guard)
            else:
                # Shell `A || B && C` is left-associative `(A || B) && C`, so
                # `C` runs even when `A` succeeded; never carry `||` guards past `&&`.
                or_guards = set()
                if op != "&&":
                    last_positive_guard = set()

            # Recursively audit any command substitutions inside the segment.
            sub_guards = _active_guards(if_stack, or_guards) | set(
                inherited_guards or ()
            )
            for sub in _extract_command_substitutions(segment):
                sub_res = audit_shell_script(
                    sub,
                    source_label,
                    rel_path,
                    start_line=line_no,
                    inherited_guards=sub_guards,
                    inherited_env=exported_env,
                )
                discovered_installs.extend(sub_res.discovered_installs)
                violations.extend(sub_res.violations)

            tokens = _tokenize_simple_command(segment)
            if not tokens:
                continue

            # Consume leading shell control keywords (`if`, `elif`, `then`, `else`, `fi`, `do`, `done`).
            while tokens and tokens[0] in ("if", "elif", "then", "else", "fi", "do", "done"):
                kw = tokens.pop(0)
                if kw == "if":
                    if_stack.append(
                        _IfFrame(
                            then_guards=set(),
                            else_guards=set(),
                            branch="cond",
                            cond_clauses=[],
                        )
                    )
                elif kw == "elif":
                    if if_stack:
                        if_stack[-1].branch = "cond"
                        if_stack[-1].cond_clauses = []
                        if_stack[-1].then_guards = set()
                        if_stack[-1].else_guards = set()
                elif kw == "then":
                    if if_stack and if_stack[-1].branch == "cond":
                        _finalize_if_condition(if_stack[-1])
                        if_stack[-1].branch = "then"
                elif kw == "else":
                    if if_stack:
                        if_stack[-1].branch = "else"
                elif kw == "fi":
                    if if_stack:
                        if_stack.pop()

            if not tokens:
                continue

            # Track `export VAR=VAL` and `unset VAR`.
            if tokens[0] == "export":
                for arg in tokens[1:]:
                    m = _ENV_ASSIGN_RE.match(arg)
                    if m:
                        exported_env[m.group(1)] = m.group(2)
                continue
            if tokens[0] == "unset":
                for arg in tokens[1:]:
                    if not arg.startswith("-"):
                        exported_env.pop(arg, None)
                continue

            # Record condition clauses when inside an `if`/`elif` condition.
            if if_stack and if_stack[-1].branch == "cond":
                clause = _parse_existence_guard(tokens)
                clause_op = op if if_stack[-1].cond_clauses else ""
                if_stack[-1].cond_clauses.append((clause_op, clause))

            guard_check = _parse_existence_guard(tokens)
            if guard_check is not None and not guard_check[0]:
                last_positive_guard = guard_check[1]
            else:
                last_positive_guard = set()

            # Unwrap leading inline env assignments and shell execution wrappers.
            unwrapped, cmd_env = _unwrap_command_prefix(tokens, exported_env)
            if not unwrapped or not _is_brew_binary(unwrapped[0]):
                continue

            brew_args = unwrapped[1:]
            if not brew_args:
                continue
            sub_idx = 0
            while sub_idx < len(brew_args) and brew_args[sub_idx].startswith("-"):
                sub_idx += 1
            if sub_idx >= len(brew_args):
                continue
            subcmd = brew_args[sub_idx]

            if subcmd in FORBIDDEN_BREW_SUBCOMMANDS:
                violations.append(
                    f"{source_label}:{line_no}: forbidden mutating Homebrew command "
                    f"'brew {subcmd}' (pre-installed formulae must not be uninstalled, "
                    "upgraded, or refreshed on hosted Intel macOS)"
                )
                continue

            if subcmd == "install":
                pkgs = [arg for arg in brew_args[sub_idx + 1 :] if not arg.startswith("-")]
                if not pkgs:
                    violations.append(
                        f"{source_label}:{line_no}: 'brew install' with no formula name"
                    )
                    continue

                active = _active_guards(if_stack, or_guards) | set(
                    inherited_guards or ()
                )
                for pkg in pkgs:
                    discovered_installs.append((rel_path, pkg))
                    if pkg not in active:
                        violations.append(
                            f"{source_label}:{line_no}: unguarded 'brew install {pkg}' "
                            f"(active guards: {sorted(active)}; guard with "
                            f"'command -v {pkg}' or 'brew list --versions {pkg}')"
                        )
                for env_name, expected_val in REQUIRED_BREW_ENV:
                    actual_val = cmd_env.get(env_name)
                    if actual_val != expected_val:
                        violations.append(
                            f"{source_label}:{line_no}: 'brew install {' '.join(pkgs)}' "
                            f"must set {env_name}={expected_val} (got {actual_val!r})"
                        )

    return BrewAuditResult(
        discovered_installs=discovered_installs,
        violations=violations,
    )


def audit_pipeline_tree(pipeline_dir: Path, root: Path) -> tuple[int, BrewAuditResult]:
    discovered_installs: list[tuple[str, str]] = []
    violations: list[str] = []
    scanned_files = 0

    yaml_files = sorted(
        list(pipeline_dir.rglob("*.yml")) + list(pipeline_dir.rglob("*.yaml"))
    )
    for yaml_path in yaml_files:
        scanned_files += 1
        for block in extract_yaml_script_blocks(yaml_path, root):
            label = (
                f"{block.rel_path} ({block.display_name})"
                if block.display_name
                else block.rel_path
            )
            res = audit_shell_script(
                block.text, label, block.rel_path, start_line=block.start_line
            )
            discovered_installs.extend(res.discovered_installs)
            violations.extend(res.violations)

    scripts_dir = pipeline_dir / "scripts"
    if scripts_dir.is_dir():
        for sh_path in sorted(scripts_dir.rglob("*.sh")):
            scanned_files += 1
            rel_path = sh_path.relative_to(root).as_posix()
            res = audit_shell_script(
                sh_path.read_text(encoding="utf-8"),
                rel_path,
                rel_path,
                start_line=1,
            )
            discovered_installs.extend(res.discovered_installs)
            violations.extend(res.violations)

    return scanned_files, BrewAuditResult(
        discovered_installs=discovered_installs,
        violations=violations,
    )


def _get_step_script(rel_yaml_path: str, display_name: str) -> str:
    blocks = extract_yaml_script_blocks(REPO_ROOT / rel_yaml_path, REPO_ROOT)
    matches = [b for b in blocks if b.display_name == display_name]
    if len(matches) != 1:
        raise AssertionError(
            f"Expected exactly 1 step named {display_name!r} in {rel_yaml_path}, "
            f"found {len(matches)}"
        )
    return matches[0].text


def _write_exec(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8", newline="\n")
    path.chmod(0o755)


class PipelineBrewGuardAuditTests(unittest.TestCase):
    def test_all_pipeline_brew_invocations_are_guarded(self) -> None:
        scanned_files, result = audit_pipeline_tree(PIPELINE_DIR, REPO_ROOT)
        self.assertGreaterEqual(
            scanned_files,
            60,
            f"Expected scanner to walk all .pipeline YAML and shell files, got {scanned_files}",
        )
        self.assertEqual(result.violations, [], "\n".join(result.violations))
        discovered = set(result.discovered_installs)
        missing = EXPECTED_PIPELINE_BREW_INSTALLS - discovered
        self.assertEqual(
            missing,
            set(),
            f"Scanner missed expected brew install sites: {sorted(missing)}",
        )

    def test_audit_rejects_unguarded_and_mutating_mutants(self) -> None:
        cases: list[tuple[str, str, str, str]] = [
            (
                "unguarded_top_level.yml",
                "steps:\n- script: |\n    brew install krb5\n",
                "unguarded 'brew install krb5'",
                "HOMEBREW_NO_AUTO_UPDATE=1",
            ),
            (
                "uninstall_then_install.yml",
                "steps:\n- script: |\n"
                "    brew uninstall cmake --ignore-dependencies || true\n"
                "    if ! command -v cmake >/dev/null 2>&1; then\n"
                "      HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install cmake\n"
                "    fi\n",
                "forbidden mutating Homebrew command 'brew uninstall'",
                "",
            ),
            (
                "brew_upgrade.yml",
                "steps:\n- bash: |\n    brew upgrade unixodbc\n",
                "forbidden mutating Homebrew command 'brew upgrade'",
                "",
            ),
            (
                "brew_reinstall.yml",
                "steps:\n- script: |\n    brew reinstall krb5\n",
                "forbidden mutating Homebrew command 'brew reinstall'",
                "",
            ),
            (
                "brew_update.yml",
                "steps:\n- script: |\n    brew update\n",
                "forbidden mutating Homebrew command 'brew update'",
                "",
            ),
            (
                "after_fi_unguarded.yml",
                "steps:\n- script: |\n"
                "    if ! command -v cmake >/dev/null 2>&1; then\n"
                "      HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install cmake\n"
                "    fi\n"
                "    HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install unixodbc\n",
                "unguarded 'brew install unixodbc'",
                "",
            ),
            (
                "wrong_package_guard.yml",
                "steps:\n- script: |\n"
                "    if ! command -v cmake >/dev/null 2>&1; then\n"
                "      HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install unixodbc\n"
                "    fi\n",
                "unguarded 'brew install unixodbc'",
                "",
            ),
            (
                "positive_branch_install.yml",
                "steps:\n- script: |\n"
                "    if command -v cmake >/dev/null 2>&1; then\n"
                "      HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install cmake\n"
                "    fi\n",
                "unguarded 'brew install cmake'",
                "",
            ),
            (
                "missing_no_auto_update.yml",
                "steps:\n- script: |\n"
                "    if ! brew list --versions krb5 >/dev/null 2>&1; then\n"
                "      HOMEBREW_NO_INSTALL_UPGRADE=1 brew install krb5\n"
                "    fi\n",
                "must set HOMEBREW_NO_AUTO_UPDATE=1",
                "",
            ),
            (
                "missing_no_install_upgrade.yml",
                "steps:\n- script: |\n"
                "    if ! brew list --versions krb5 >/dev/null 2>&1; then\n"
                "      HOMEBREW_NO_AUTO_UPDATE=1 brew install krb5\n"
                "    fi\n",
                "must set HOMEBREW_NO_INSTALL_UPGRADE=1",
                "",
            ),
            (
                "zero_env_value.yml",
                "steps:\n- script: |\n"
                "    if ! brew list --versions krb5 >/dev/null 2>&1; then\n"
                "      HOMEBREW_NO_AUTO_UPDATE=0 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install krb5\n"
                "    fi\n",
                "must set HOMEBREW_NO_AUTO_UPDATE=1",
                "",
            ),
            (
                "single_line_script.yml",
                "steps:\n- script: brew install cmake\n",
                "unguarded 'brew install cmake'",
                "",
            ),
            (
                "yaml_extension.yaml",
                "steps:\n- script: |\n    brew install krb5\n",
                "unguarded 'brew install krb5'",
                "",
            ),
            (
                "full_path_brew.yml",
                "steps:\n- script: |\n    /usr/local/bin/brew install krb5\n",
                "unguarded 'brew install krb5'",
                "",
            ),
            (
                "leading_flag_install.yml",
                "steps:\n- script: |\n    brew --quiet install krb5\n",
                "unguarded 'brew install krb5'",
                "",
            ),
            (
                "leading_flag_uninstall.yml",
                "steps:\n- script: |\n    brew -q uninstall cmake\n",
                "forbidden mutating Homebrew command 'brew uninstall'",
                "",
            ),
            (
                "or_then_and_precedence_trap.yml",
                "steps:\n- script: |\n"
                "    command -v cmake >/dev/null 2>&1 || echo missing && "
                "HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install cmake\n",
                "unguarded 'brew install cmake'",
                "",
            ),
            (
                "command_prefix_install.yml",
                "steps:\n- script: |\n    command brew install cmake\n",
                "unguarded 'brew install cmake'",
                "HOMEBREW_NO_AUTO_UPDATE=1",
            ),
            (
                "command_prefix_uninstall.yml",
                "steps:\n- script: |\n    command brew uninstall cmake\n",
                "forbidden mutating Homebrew command 'brew uninstall'",
                "",
            ),
            (
                "command_p_double_dash_install.yml",
                "steps:\n- script: |\n    command -p -- brew install krb5\n",
                "unguarded 'brew install krb5'",
                "",
            ),
            (
                "exec_prefix_uninstall.yml",
                "steps:\n- script: |\n    exec brew uninstall cmake\n",
                "forbidden mutating Homebrew command 'brew uninstall'",
                "",
            ),
            (
                "time_prefix_install.yml",
                "steps:\n- script: |\n    time -p brew install krb5\n",
                "unguarded 'brew install krb5'",
                "",
            ),
            (
                "nohup_prefix_upgrade.yml",
                "steps:\n- script: |\n    nohup brew upgrade unixodbc\n",
                "forbidden mutating Homebrew command 'brew upgrade'",
                "",
            ),
            (
                "nice_prefix_install.yml",
                "steps:\n- script: |\n    nice -n 10 brew install cmake\n",
                "unguarded 'brew install cmake'",
                "",
            ),
            (
                "sudo_prefix_install.yml",
                "steps:\n- script: |\n    sudo -E brew install krb5\n",
                "unguarded 'brew install krb5'",
                "",
            ),
            (
                "env_unset_breaks_required_var.yml",
                "steps:\n- script: |\n"
                "    export HOMEBREW_NO_AUTO_UPDATE=1\n"
                "    export HOMEBREW_NO_INSTALL_UPGRADE=1\n"
                "    if ! command -v cmake >/dev/null 2>&1; then\n"
                "      env -u HOMEBREW_NO_AUTO_UPDATE brew install cmake\n"
                "    fi\n",
                "must set HOMEBREW_NO_AUTO_UPDATE=1",
                "",
            ),
            (
                "env_ignore_clears_required_vars.yml",
                "steps:\n- script: |\n"
                "    export HOMEBREW_NO_AUTO_UPDATE=1\n"
                "    export HOMEBREW_NO_INSTALL_UPGRADE=1\n"
                "    if ! command -v cmake >/dev/null 2>&1; then\n"
                "      env -i brew install cmake\n"
                "    fi\n",
                "must set HOMEBREW_NO_AUTO_UPDATE=1",
                "HOMEBREW_NO_INSTALL_UPGRADE=1",
            ),
            (
                "scripts/unguarded.sh",
                "#!/bin/bash\nset -euo pipefail\nbrew install unixodbc\n",
                "unguarded 'brew install unixodbc'",
                "",
            ),
        ]

        for rel_file, content, expected_msg, extra_msg in cases:
            with self.subTest(mutant=rel_file):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    pipe = root / ".pipeline"
                    target = pipe / rel_file
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text(content, encoding="utf-8", newline="\n")
                    _, res = audit_pipeline_tree(pipe, root)
                    joined = "\n".join(res.violations)
                    self.assertIn(expected_msg, joined, f"Violations were:\n{joined}")
                    if extra_msg:
                        self.assertIn(extra_msg, joined)

    def test_audit_accepts_valid_guards_comments_and_readonly_brew(self) -> None:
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
    # Comments mentioning `brew install foo` or `brew uninstall bar` are ignored.
    echo "brew install foo"
    echo 'brew uninstall bar'
    if ! command -v cmake >/dev/null 2>&1; then
      HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install cmake
    fi
    if ! brew list --versions unixodbc >/dev/null 2>&1; then
      HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install unixodbc
    fi
    if command -v python >/dev/null 2>&1; then
      echo "python ok"
    else
      HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install python
    fi
    command -v ninja >/dev/null 2>&1 || HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install ninja
    export HOMEBREW_NO_AUTO_UPDATE=1
    export HOMEBREW_NO_INSTALL_UPGRADE=1
    if ! brew list --versions krb5 >/dev/null 2>&1; then
      brew install krb5
    fi
    # Read-only `command -v` / `command -V` queries on `brew` must remain allowed.
    command -v brew >/dev/null 2>&1
    command -V brew >/dev/null 2>&1
    if ! command brew list --versions git >/dev/null 2>&1; then
      HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 command brew install git
    fi
    PREFIX="$(brew --prefix krb5)"
    echo "$PREFIX"
  displayName: 'Valid guarded installs'
""",
                encoding="utf-8",
                newline="\n",
            )
            (pipe / "scripts" / "comment_only.sh").write_text(
                "#!/bin/bash\n# Historical note: brew install docker used to build from source.\n",
                encoding="utf-8",
                newline="\n",
            )
            _, res = audit_pipeline_tree(pipe, root)
            self.assertEqual(res.violations, [], "\n".join(res.violations))
            self.assertEqual(
                set(res.discovered_installs),
                {
                    (".pipeline/templates/valid.yml", "cmake"),
                    (".pipeline/templates/valid.yml", "unixodbc"),
                    (".pipeline/templates/valid.yml", "python"),
                    (".pipeline/templates/valid.yml", "ninja"),
                    (".pipeline/templates/valid.yml", "krb5"),
                    (".pipeline/templates/valid.yml", "git"),
                },
            )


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
    if [ "$pkg" = "krb5" ] && [ -n "${FAKE_KRB5_CREATE_ON_INSTALL:-}" ]; then
      printf '1\\n' > "${FAKE_KRB5_PREFIX_READY_FLAG:?}"
    fi
    if [ "$pkg" = "python" ] && [ -n "${FAKE_PYTHON_STAGING:-}" ]; then
      # Model real Homebrew layout: unversioned `python`/`pip` live under
      # `<python_prefix>/libexec/bin`, never directly on the default PATH.
      "${FAKE_HOST_PYTHON:?}" -c '
import os, pathlib, shutil, sys
staging = pathlib.Path(sys.argv[1])
dest = pathlib.Path(sys.argv[2]) / "libexec" / "bin"
dest.mkdir(parents=True, exist_ok=True)
for name in ("python", "pip"):
    target = dest / name
    shutil.copyfile(staging / name, target)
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
      if [ -n "${FAKE_KRB5_CREATE_ON_INSTALL:-}" ] && [ ! -f "${FAKE_KRB5_PREFIX_READY_FLAG:?}" ]; then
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
    printf '%s\\n' "${FAKE_GENERIC_PREFIX:-/opt/fake}"
    exit 0
    ;;
  *)
    printf 'unexpected brew subcommand: %s\\n' "$*" >&2
    exit 99
    ;;
esac
"""

FAKE_PYTHON = """\
#!/bin/bash
if [ "${1:-}" = "--version" ]; then
  printf 'Python 3.13.0\\n'
  exit 0
fi
if [ "${1:-}" = "-c" ]; then
  printf '/fake/python/prefix\\n'
  exit 0
fi
exit 0
"""

FAKE_PIP = """\
#!/bin/bash
printf 'pip|%s\\n' "$*" >> "${FAKE_CALL_LOG:?}"
if [ "${1:-}" = "--version" ]; then
  printf 'pip 26.0\\n'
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


class MacosBrewStepExecutionTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="macos-brew-guards-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.workspace = self.root / "work"
        self.workspace.mkdir()
        self.fake_bin = self.root / "bin"
        self.fake_bin.mkdir()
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

        _write_exec(self.fake_bin / "brew", FAKE_BREW)
        _write_exec(
            self.workspace / ".pipeline" / "scripts" / "install-rustup.sh",
            FAKE_INSTALL_RUSTUP,
        )

    def _mark_installed(self, pkg: str) -> None:
        (self.installed_dir / pkg).write_text("preinstalled\n", encoding="utf-8")

    def _read_brew_log(self) -> list[str]:
        if not self.brew_log.exists():
            return []
        return self.brew_log.read_text(encoding="utf-8").splitlines()

    def _run_step(
        self,
        rel_yaml_path: str,
        display_name: str,
        *,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        bash = _require_bash(self)
        script = _get_step_script(rel_yaml_path, display_name)
        # Isolate PATH to fake_bin so host-installed cmake/python never divert a miss path.
        env = {
            "PATH": str(self.fake_bin),
            "FAKE_BIN": self.fake_bin.as_posix(),
            "FAKE_HOST_PYTHON": Path(sys.executable).as_posix(),
            "FAKE_BREW_LOG": self.brew_log.as_posix(),
            "FAKE_CALL_LOG": self.call_log.as_posix(),
            "FAKE_INSTALLED_DIR": self.installed_dir.as_posix(),
            "FAKE_KRB5_PREFIX": self.krb5_prefix.as_posix(),
            "FAKE_PYTHON_PREFIX": self.python_prefix.as_posix(),
            "FAKE_PYTHON_PREFIX_HOST": str(self.python_prefix),
            "FAKE_MISSING_PREFIX": self.missing_prefix.as_posix(),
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
            '  PATH="$(cygpath -u "${FAKE_BIN:?}")"\n'
            'else\n'
            '  PATH="${FAKE_BIN:?}"\n'
            'fi\n'
            'export PATH FAKE_KRB5_PREFIX FAKE_PYTHON_PREFIX FAKE_MISSING_PREFIX\n'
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

    def test_install_dependencies_reuses_preinstalled_python_and_krb5(self) -> None:
        _write_exec(self.fake_bin / "python", FAKE_PYTHON)
        _write_exec(self.fake_bin / "pip", FAKE_PIP)
        self._mark_installed("krb5")

        res = self._run_step(
            ".pipeline/templates/install-dependencies.yml",
            "Install MacOS dependencies",
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self._read_brew_log(),
            [
                "brew|||list --versions krb5",
                "brew|||--prefix krb5",
            ],
        )
        out_lines = res.stdout.splitlines()
        self.assertIn("/fake/python/prefix", out_lines)
        ldflags = [l for l in out_lines if l.startswith("##vso[task.setvariable variable=LDFLAGS]")]
        cppflags = [l for l in out_lines if l.startswith("##vso[task.setvariable variable=CPPFLAGS]")]
        pkgconfig = [
            l for l in out_lines if l.startswith("##vso[task.setvariable variable=PKG_CONFIG_PATH]")
        ]
        path_lines = [
            line for line in out_lines if line.startswith("##vso[task.setvariable variable=PATH]")
        ]
        self.assertEqual(len(ldflags), 1)
        self.assertEqual(len(cppflags), 1)
        self.assertEqual(len(pkgconfig), 1)
        self.assertEqual(len(path_lines), 1)
        if os.name == "nt":
            self.assertTrue(ldflags[0].endswith(f"/{self.krb5_prefix.name}/lib"), ldflags[0])
            self.assertTrue(cppflags[0].endswith(f"/{self.krb5_prefix.name}/include"), cppflags[0])
            self.assertTrue(
                pkgconfig[0].endswith(f"/{self.krb5_prefix.name}/lib/pkgconfig"), pkgconfig[0]
            )
            path_val = path_lines[0].split("]", 1)[1]
            parts = path_val.split(":")
            self.assertEqual(len(parts), 2, path_lines[0])
            self.assertTrue(parts[0].endswith(f"/{self.krb5_prefix.name}/bin"), path_lines[0])
            self.assertTrue(parts[1].endswith(f"/{self.fake_bin.name}"), path_lines[0])
        else:
            prefix = self.krb5_prefix.as_posix()
            self.assertEqual(ldflags[0], f"##vso[task.setvariable variable=LDFLAGS]-L{prefix}/lib")
            self.assertEqual(
                cppflags[0], f"##vso[task.setvariable variable=CPPFLAGS]-I{prefix}/include"
            )
            self.assertEqual(
                pkgconfig[0],
                f"##vso[task.setvariable variable=PKG_CONFIG_PATH]{prefix}/lib/pkgconfig",
            )
            self.assertEqual(
                path_lines[0],
                f"##vso[task.setvariable variable=PATH]{prefix}/bin:{self.fake_bin.as_posix()}",
            )
        self.assertIn("install-rustup", self.call_log.read_text(encoding="utf-8").splitlines())

    def test_install_dependencies_preserves_existing_python_home(self) -> None:
        _write_exec(self.fake_bin / "python", FAKE_PYTHON)
        _write_exec(self.fake_bin / "pip", FAKE_PIP)
        self._mark_installed("krb5")

        res = self._run_step(
            ".pipeline/templates/install-dependencies.yml",
            "Install MacOS dependencies",
            extra_env={"PYTHON_HOME": "/preset/python/home"},
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("/preset/python/home", res.stdout.splitlines())
        self.assertNotIn("/fake/python/prefix", res.stdout.splitlines())

    def test_install_dependencies_fallback_installs_missing_krb5_with_env(self) -> None:
        _write_exec(self.fake_bin / "python", FAKE_PYTHON)
        _write_exec(self.fake_bin / "pip", FAKE_PIP)
        ready_flag = self.root / "krb5-ready"

        res = self._run_step(
            ".pipeline/templates/install-dependencies.yml",
            "Install MacOS dependencies",
            extra_env={
                "FAKE_KRB5_CREATE_ON_INSTALL": "1",
                "FAKE_KRB5_PREFIX_READY_FLAG": ready_flag.as_posix(),
            },
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self._read_brew_log(),
            [
                "brew|||list --versions krb5",
                "brew|1|1|install krb5",
                "brew|||--prefix krb5",
            ],
        )

    def test_install_dependencies_fallback_installs_missing_python_with_env(self) -> None:
        _write_exec(self.staging / "python", FAKE_PYTHON)
        _write_exec(self.staging / "pip", FAKE_PIP)
        self._mark_installed("krb5")
        ready_flag = self.root / "python-ready"

        res = self._run_step(
            ".pipeline/templates/install-dependencies.yml",
            "Install MacOS dependencies",
            extra_env={
                "FAKE_PYTHON_STAGING": self.staging.as_posix(),
                "FAKE_PYTHON_READY_FLAG": ready_flag.as_posix(),
            },
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        # Ensure stubs were placed only under <python_prefix>/libexec/bin, never in fake_bin.
        self.assertFalse((self.fake_bin / "python").exists())
        self.assertFalse((self.fake_bin / "pip").exists())
        self.assertTrue((self.python_prefix / "libexec" / "bin" / "python").exists())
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
        out_lines = res.stdout.splitlines()
        self.assertIn("/fake/python/prefix", out_lines)
        path_lines = [
            line for line in out_lines if line.startswith("##vso[task.setvariable variable=PATH]")
        ]
        self.assertEqual(len(path_lines), 1)
        parts = path_lines[0].split("]", 1)[1].split(":")
        self.assertEqual(len(parts), 3, path_lines[0])
        self.assertTrue(parts[0].endswith(f"/{self.krb5_prefix.name}/bin"), path_lines[0])
        self.assertTrue(
            parts[1].endswith(f"/{self.python_prefix.name}/libexec/bin"), path_lines[0]
        )
        self.assertTrue(parts[2].endswith(f"/{self.fake_bin.name}"), path_lines[0])

    def test_install_dependencies_exposes_preinstalled_brew_python_without_reinstalling(
        self,
    ) -> None:
        # Homebrew already has `python` installed, but unversioned `python` is absent from PATH.
        libexec_bin = self.python_prefix / "libexec" / "bin"
        _write_exec(libexec_bin / "python", FAKE_PYTHON)
        _write_exec(libexec_bin / "pip", FAKE_PIP)
        self._mark_installed("python")
        self._mark_installed("krb5")

        res = self._run_step(
            ".pipeline/templates/install-dependencies.yml",
            "Install MacOS dependencies",
        )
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
        self.assertIn("/fake/python/prefix", res.stdout.splitlines())

    def test_install_dependencies_fails_closed_on_install_or_prefix_errors(self) -> None:
        with self.subTest("brew --prefix python fails during fallback"):
            self._mark_installed("python")
            self._mark_installed("krb5")
            res = self._run_step(
                ".pipeline/templates/install-dependencies.yml",
                "Install MacOS dependencies",
                extra_env={"FAKE_PREFIX_FAIL": "python"},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertNotIn("##vso[task.setvariable", res.stdout)

        with self.subTest("brew --prefix python lacks libexec/bin directory"):
            self.brew_log.unlink(missing_ok=True)
            self._mark_installed("python")
            self._mark_installed("krb5")
            res = self._run_step(
                ".pipeline/templates/install-dependencies.yml",
                "Install MacOS dependencies",
                extra_env={"FAKE_PYTHON_PREFIX": self.missing_prefix.as_posix()},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("Homebrew python libexec/bin not found", res.stderr)
            self.assertNotIn("##vso[task.setvariable", res.stdout)

        (self.installed_dir / "python").unlink(missing_ok=True)
        (self.installed_dir / "krb5").unlink(missing_ok=True)
        _write_exec(self.fake_bin / "python", FAKE_PYTHON)
        _write_exec(self.fake_bin / "pip", FAKE_PIP)

        with self.subTest("brew install krb5 fails"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_step(
                ".pipeline/templates/install-dependencies.yml",
                "Install MacOS dependencies",
                extra_env={"FAKE_INSTALL_FAIL": "krb5"},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertNotIn("##vso[task.setvariable", res.stdout)
            self.assertFalse(
                self.call_log.exists()
                and "install-rustup" in self.call_log.read_text(encoding="utf-8")
            )

        self._mark_installed("krb5")
        with self.subTest("brew --prefix krb5 fails"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_step(
                ".pipeline/templates/install-dependencies.yml",
                "Install MacOS dependencies",
                extra_env={"FAKE_PREFIX_FAIL": "krb5"},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertNotIn("##vso[task.setvariable", res.stdout)

        with self.subTest("brew --prefix krb5 points to missing directory"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_step(
                ".pipeline/templates/install-dependencies.yml",
                "Install MacOS dependencies",
                extra_env={"FAKE_KRB5_PREFIX": self.missing_prefix.as_posix()},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("Homebrew krb5 prefix not found", res.stderr)
            self.assertNotIn("##vso[task.setvariable", res.stdout)

    def test_mssql_python_macos_cmake_hit_miss_and_failure(self) -> None:
        yaml_path = ".pipeline/templates/test-mssql-python-macos-template.yml"
        step_name = "Install CMake"

        with self.subTest("preinstalled cmake skips brew completely"):
            _write_exec(self.fake_bin / "cmake", FAKE_CMAKE)
            res = self._run_step(yaml_path, step_name)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(self._read_brew_log(), [])

        (self.fake_bin / "cmake").unlink()
        with self.subTest("missing cmake invokes brew install with no-upgrade env"):
            res = self._run_step(yaml_path, step_name)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(self._read_brew_log(), ["brew|1|1|install cmake"])

        with self.subTest("failing brew install cmake fails closed"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_step(
                yaml_path, step_name, extra_env={"FAKE_INSTALL_FAIL": "cmake"}
            )
            self.assertNotEqual(res.returncode, 0)

    def test_validation_stages_odbc_e2e_deps_hit_miss_matrix_and_failure(self) -> None:
        yaml_path = ".pipeline/templates/validation-stages.yml"
        step_name = "Install ODBC C++ e2e dependencies (macOS)"

        matrix = [
            (True, True, ["brew|||list --versions unixodbc"]),
            (True, False, ["brew|||list --versions unixodbc", "brew|1|1|install unixodbc"]),
            (False, True, ["brew|1|1|install cmake", "brew|||list --versions unixodbc"]),
            (
                False,
                False,
                [
                    "brew|1|1|install cmake",
                    "brew|||list --versions unixodbc",
                    "brew|1|1|install unixodbc",
                ],
            ),
        ]
        for has_cmake, has_unixodbc, expected_calls in matrix:
            with self.subTest(has_cmake=has_cmake, has_unixodbc=has_unixodbc):
                self.brew_log.unlink(missing_ok=True)
                cmake_path = self.fake_bin / "cmake"
                if has_cmake:
                    _write_exec(cmake_path, FAKE_CMAKE)
                else:
                    cmake_path.unlink(missing_ok=True)
                unixodbc_flag = self.installed_dir / "unixodbc"
                if has_unixodbc:
                    self._mark_installed("unixodbc")
                else:
                    unixodbc_flag.unlink(missing_ok=True)

                res = self._run_step(yaml_path, step_name)
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                self.assertEqual(self._read_brew_log(), expected_calls)

        with self.subTest("failing brew install unixodbc fails closed"):
            self.brew_log.unlink(missing_ok=True)
            _write_exec(self.fake_bin / "cmake", FAKE_CMAKE)
            (self.installed_dir / "unixodbc").unlink(missing_ok=True)
            res = self._run_step(
                yaml_path, step_name, extra_env={"FAKE_INSTALL_FAIL": "unixodbc"}
            )
            self.assertNotEqual(res.returncode, 0)

    def test_build_template_js_cmake_hit_miss_and_failure(self) -> None:
        yaml_path = ".pipeline/templates/build-template.yml"
        step_name = "Install CMake for JS source dependencies"

        with self.subTest("preinstalled cmake skips brew completely"):
            _write_exec(self.fake_bin / "cmake", FAKE_CMAKE)
            res = self._run_step(yaml_path, step_name)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(self._read_brew_log(), [])

        (self.fake_bin / "cmake").unlink()
        with self.subTest("missing cmake invokes brew install with no-upgrade env"):
            res = self._run_step(yaml_path, step_name)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(self._read_brew_log(), ["brew|1|1|install cmake"])

        with self.subTest("failing brew install cmake fails closed"):
            self.brew_log.unlink(missing_ok=True)
            res = self._run_step(
                yaml_path, step_name, extra_env={"FAKE_INSTALL_FAIL": "cmake"}
            )
            self.assertNotEqual(res.returncode, 0)


if __name__ == "__main__":
    unittest.main()
