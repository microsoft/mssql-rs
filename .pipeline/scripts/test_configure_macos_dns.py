# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Unit and wiring tests for .pipeline/scripts/configure-macos-dns.sh.

Runs under `python3 -m unittest discover -s .pipeline/scripts -p 'test_*.py'`
in Build_Linux without external dependencies (stdlib only).
"""

from __future__ import annotations

import ctypes
import json
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path
from unittest import mock


HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
SCRIPT = HERE / "configure-macos-dns.sh"
CHECKOUT = REPO_ROOT / ".pipeline" / "templates" / "checkout-macos.yml"
BASH = shutil.which("bash")

DEFAULT_SCUTIL = """\
DNS configuration

resolver #1
  nameserver[0] : 192.168.64.1
  if_index : 5 (en0)
  flags    : Request A records
  reach    : 0x00020002 (Reachable,Directly Reachable Address)

resolver #2
  domain   : local
  options  : mdns
  timeout  : 5

DNS configuration (for scoped queries)

resolver #1
  nameserver[0] : 192.168.64.1
  if_index : 5 (en0)
  flags    : Scoped, Request A records
"""

DEFAULT_SERVICE_ORDER = """\
An asterisk (*) denotes that a network service is disabled.
(1) Ethernet
(Hardware Port: Ethernet, Device: en0)
"""

FAKE_ROUTE = """\
#!/usr/bin/env bash
printf '%s\\n' "${FAKE_ROUTE_OUT:-   interface: en0}"
"""

FAKE_SCUTIL = """\
#!/usr/bin/env bash
cat "$FAKE_SCUTIL_FILE"
"""

FAKE_SW_VERS = """\
#!/usr/bin/env bash
case "${1:-}" in
  -productName) echo "macOS" ;;
  -productVersion) echo "15.8.3" ;;
  *) echo "macOS 15.8.3" ;;
esac
"""

FAKE_DSCACHEUTIL = """\
#!/usr/bin/env bash
printf 'dscacheutil %s\\n' "$*" >> "$FAKE_CALL_LOG"
"""

FAKE_KILLALL = """\
#!/usr/bin/env bash
printf 'killall %s\\n' "$*" >> "$FAKE_CALL_LOG"
"""

FAKE_SLEEP = """\
#!/usr/bin/env bash
printf 'sleep %s\\n' "$*" >> "$FAKE_CALL_LOG"
if [ "${FAKE_SETTLE_TERM:-0}" = "1" ] && [ "$1" = "1" ]; then
  echo "simulated cancellation after mutation" >&2
  kill -TERM "$PPID"
  exit 0
fi
if [ "${FAKE_SETTLE_ABORT:-0}" = "1" ] && [ "$1" = "1" ]; then
  echo "simulated unexpected settle failure" >&2
  exit 23
fi
if [ "${FAKE_SETTLE_SKIP:-0}" = "1" ]; then
  exit 0
fi
exec /bin/sleep "$@"
"""

FAKE_NETWORKSETUP = """\
#!/usr/bin/env bash
cmd="${1:-}"
shift || true
case "$cmd" in
  -listnetworkserviceorder)
    cat "$FAKE_SERVICE_ORDER_FILE"
    ;;
  -getdnsservers)
    cat "$FAKE_GETDNS_FILE"
    exit "${FAKE_GETDNS_EXIT:-0}"
    ;;
  -setdnsservers)
    python3 -c '
import json, os, sys
log_path = os.environ["FAKE_SETDNS_LOG"]
with open(log_path, "a", encoding="utf-8") as fh:
    fh.write(json.dumps(sys.argv[1:]) + "\\n")
with open(log_path, encoding="utf-8") as fh:
    call_num = sum(1 for ln in fh if ln.strip())
fail_call = os.environ.get("FAKE_SETDNS_FAIL_CALL", "")
if fail_call and str(call_num) == fail_call:
    print("simulated networksetup -setdnsservers failure", file=sys.stderr)
    sys.exit(1)
sys.exit(int(os.environ.get("FAKE_SETDNS_EXIT", "0")))
' "$@"
    ;;
  *)
    echo "unexpected networksetup $cmd" >&2
    exit 2
    ;;
esac
"""

FAKE_SUDO = """\
#!/usr/bin/env bash
if [ "${1:-}" = "-n" ]; then
  shift
fi
printf 'sudo %s\\n' "$*" >> "$FAKE_CALL_LOG"
if [ "${FAKE_SUDO_FAIL:-0}" = "1" ] && [ "${1:-}" = "networksetup" ]; then
  echo "sudo: a password is required" >&2
  exit 1
fi
exec "$@"
"""

FAKE_DIG = """\
#!/usr/bin/env bash
server="default"
host=""
for arg in "$@"; do
  case "$arg" in
    @*) server="${arg#@}" ;;
    +*|A) ;;
    *) host="$arg" ;;
  esac
done
for blocked in ${FAKE_DIG_BLOCKED:-}; do
  if [ "$server" = "$blocked" ]; then
    printf ';; connection timed out; no servers could be reached\\n'
    exit 9
  fi
done
printf '; <<>> DiG 9.10.6 <<>> @%s %s A\\n;; Got answer:\\n;; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 4242\\n\\n;; ANSWER SECTION:\\n%s. 60 IN A 151.101.66.137\\n\\n;; Query time: 4 msec\\n' "$server" "$host" "$host"
"""

FAKE_CURL = """\
#!/usr/bin/env bash
url=""
for arg in "$@"; do
  case "$arg" in
    http://*|https://*) url="$arg" ;;
  esac
done
printf 'curl %s\\n' "$url" >> "$FAKE_CALL_LOG"
if [ "${FAKE_CURL_INT:-0}" = "1" ]; then
  echo "simulated SIGINT during curl verification" >&2
  kill -INT "$PPID"
  exit 0
fi
if [ "${FAKE_CURL_FAIL:-0}" = "1" ]; then
  exit 6
fi
echo "  curl OK   $url http=200 dns=0.004s total=0.030s"
"""

SITECUSTOMIZE = """\
import os, signal, socket, time
_orig_getaddrinfo = socket.getaddrinfo
def _fake_getaddrinfo(host, port, *args, **kwargs):
    pid_file = os.environ.get("FAKE_GETADDRINFO_PID_FILE")
    if pid_file:
        tmp = pid_file + ".tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            fh.write(str(os.getpid()) + "\\n")
        os.replace(tmp, pid_file)
    if os.environ.get("FAKE_GETADDRINFO_HANG") == "1":
        for sig_name in ("SIGINT", "SIGTERM", "SIGHUP"):
            sig = getattr(signal, sig_name, None)
            if sig is not None:
                try:
                    signal.signal(sig, signal.SIG_IGN)
                except (OSError, ValueError):
                    pass
        time.sleep(60)
    if os.environ.get("FAKE_GETADDRINFO_FAIL") == "1":
        raise socket.gaierror(8, "nodename nor servname provided, or not known")
    if os.environ.get("FAKE_GETADDRINFO_STUB") == "1":
        return [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("151.101.66.137", port))]
    return _orig_getaddrinfo(host, port, *args, **kwargs)
socket.getaddrinfo = _fake_getaddrinfo
"""


def _is_pid_alive(pid: int) -> bool:
    if sys.platform == "win32":
        process_query_limited_info = 0x1000
        still_active = 259
        handle = ctypes.windll.kernel32.OpenProcess(process_query_limited_info, False, pid)
        if not handle:
            return False
        try:
            code = ctypes.c_ulong()
            if not ctypes.windll.kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                return False
            return code.value == still_active
        finally:
            ctypes.windll.kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def _force_kill_pid(pid: int) -> None:
    if sys.platform == "win32":
        process_terminate = 0x0001
        handle = ctypes.windll.kernel32.OpenProcess(process_terminate, False, pid)
        if handle:
            try:
                ctypes.windll.kernel32.TerminateProcess(handle, 1)
            finally:
                ctypes.windll.kernel32.CloseHandle(handle)
        return
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def _write_exec(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8", newline="\n")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _strip_yaml_scalar(raw: str) -> str:
    """Strip inline comment (outside quotes) and surrounding quotes from a YAML scalar."""
    val = raw.strip()
    if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
        return val[1:-1].strip()
    if " #" in val:
        val = val.split(" #", 1)[0].strip()
    return val.strip("'\"")


def _extract_first_step_from_lines(
    lines: list[str], steps_idx: int, steps_indent: int
) -> tuple[str | None, str | None, bool]:
    """Return (kind, value, continue_on_error) for the first item under a steps: key."""
    in_first = False
    first_indent = None
    kind: str | None = None
    value: str | None = None
    continue_on_error = False

    for line in lines[steps_idx + 1 :]:
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        if not in_first:
            if indent < steps_indent or (indent == steps_indent and not stripped.startswith("- ")):
                break
            if stripped.startswith("- "):
                in_first = True
                first_indent = indent
                m_script = re.match(r"^-\s+script:\s*(.+)$", stripped)
                m_tmpl = re.match(r"^-\s+template:\s*(.+)$", stripped)
                if m_script:
                    kind = "script"
                    value = _strip_yaml_scalar(m_script.group(1))
                elif m_tmpl:
                    kind = "template"
                    value = _strip_yaml_scalar(m_tmpl.group(1))
                else:
                    kind = "other"
                    value = stripped
            continue

        assert first_indent is not None
        if indent <= first_indent:
            break
        if stripped.startswith("continueOnError:"):
            continue_on_error = _strip_yaml_scalar(stripped.split(":", 1)[1]).lower() == "true"

    return kind, value, continue_on_error


def _resolve_first_step(
    yaml_path: Path,
    repo_root: Path,
    lines: list[str],
    steps_idx: int,
    steps_indent: int,
    *,
    _depth: int = 0,
) -> tuple[str | None, bool]:
    """Resolve the first executable script under steps:, following template delegations."""
    kind, value, cont = _extract_first_step_from_lines(lines, steps_idx, steps_indent)
    if kind == "script":
        return value, cont
    if kind == "template" and value and _depth < 5:
        rel_ref = value.split("@", 1)[0]
        target = (
            repo_root / rel_ref.lstrip("/")
            if rel_ref.startswith("/")
            else yaml_path.parent / rel_ref
        )
        if not target.is_file():
            return None, cont
        if target.resolve() == (repo_root / ".pipeline/templates/checkout-macos.yml").resolve():
            return "template: checkout-macos.yml", cont
        t_lines = target.read_text(encoding="utf-8").splitlines()
        for idx, t_line in enumerate(t_lines):
            if t_line.strip() == "steps:":
                t_indent = len(t_line) - len(t_line.lstrip(" "))
                t_script, t_cont = _resolve_first_step(
                    target, repo_root, t_lines, idx, t_indent, _depth=_depth + 1
                )
                return t_script, cont or t_cont
    return None, cont


def _discover_hosted_macos_jobs(
    pipeline_dir: Path, repo_root: Path
) -> list[dict[str, object]]:
    """Scan all .pipeline/**/*.yml|yaml files for jobs using vmImage: macOS-*."""
    job_re = re.compile(r"^(?P<lead>\s*)-\s+(?P<key>job|deployment):\s*(?P<name>.+?)\s*$")
    yaml_files = sorted(
        set(pipeline_dir.rglob("*.yml")) | set(pipeline_dir.rglob("*.yaml"))
    )
    discovered: list[dict[str, object]] = []

    for yml in yaml_files:
        lines = yml.read_text(encoding="utf-8").splitlines()
        rel = yml.relative_to(repo_root).as_posix()
        i = 0
        while i < len(lines):
            m = job_re.match(lines[i])
            if not m:
                i += 1
                continue
            job_indent = len(m.group("lead"))
            key_indent = m.start("key")
            job_name = _strip_yaml_scalar(m.group("name"))
            pool_indent: int | None = None
            vm_image: str | None = None
            steps_idx: int | None = None
            steps_indent: int | None = None

            j = i + 1
            while j < len(lines):
                line = lines[j]
                stripped = line.strip()
                if not stripped or stripped.startswith("#"):
                    j += 1
                    continue
                indent = len(line) - len(line.lstrip(" "))
                if indent <= job_indent:
                    break

                if pool_indent is not None and indent <= pool_indent:
                    pool_indent = None

                if indent == key_indent and stripped == "pool:":
                    pool_indent = indent
                elif pool_indent is not None and indent > pool_indent:
                    m_vm = re.match(r"^vmImage:\s*(.+)$", stripped)
                    if m_vm:
                        vm_image = _strip_yaml_scalar(m_vm.group(1))
                elif indent == key_indent and stripped == "steps:" and steps_idx is None:
                    steps_idx = j
                    steps_indent = indent
                j += 1

            if vm_image and vm_image.lower().startswith("macos-"):
                if steps_idx is not None and steps_indent is not None:
                    first_script, cont = _resolve_first_step(
                        yml, repo_root, lines, steps_idx, steps_indent
                    )
                else:
                    first_script, cont = None, False
                discovered.append(
                    {
                        "file": rel,
                        "job": job_name,
                        "vm_image": vm_image,
                        "first_script": first_script,
                        "continue_on_error": cont,
                    }
                )
            i = j

    return discovered


@unittest.skipIf(BASH is None, "needs Bash")
class ConfigureMacosDnsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.fake_bin = self.root / "bin"
        self.fake_bin.mkdir()

        # Wrapper ensures `python3` inside Git Bash on Windows and on Linux
        # always resolves to the current test interpreter.
        py_exec = Path(sys.executable).as_posix()
        _write_exec(
            self.fake_bin / "python3",
            f'#!/usr/bin/env bash\nexec "{py_exec}" "$@"\n',
        )
        for name, body in (
            ("route", FAKE_ROUTE),
            ("scutil", FAKE_SCUTIL),
            ("sw_vers", FAKE_SW_VERS),
            ("dscacheutil", FAKE_DSCACHEUTIL),
            ("killall", FAKE_KILLALL),
            ("sleep", FAKE_SLEEP),
            ("networksetup", FAKE_NETWORKSETUP),
            ("sudo", FAKE_SUDO),
            ("dig", FAKE_DIG),
            ("curl", FAKE_CURL),
        ):
            _write_exec(self.fake_bin / name, body)

        self.site_dir = self.root / "site"
        self.site_dir.mkdir()
        (self.site_dir / "sitecustomize.py").write_text(
            SITECUSTOMIZE, encoding="utf-8", newline="\n"
        )

        self.scutil_file = self.root / "scutil.txt"
        self.service_order_file = self.root / "services.txt"
        self.getdns_file = self.root / "getdns.txt"
        self.resolv_file = self.root / "resolv.conf"
        self.setdns_log = self.root / "setdns.jsonl"
        self.call_log = self.root / "calls.log"

        self.scutil_file.write_text(DEFAULT_SCUTIL, encoding="utf-8", newline="\n")
        self.service_order_file.write_text(
            DEFAULT_SERVICE_ORDER, encoding="utf-8", newline="\n"
        )
        self.getdns_file.write_text(
            "There aren't any DNS Servers set on Ethernet.\n",
            encoding="utf-8",
            newline="\n",
        )
        self.resolv_file.write_text(
            "nameserver 192.168.64.1\n", encoding="utf-8", newline="\n"
        )

    def _build_env(self, extra_env: dict[str, str] | None = None) -> dict[str, str]:
        existing_py = os.environ.get("PYTHONPATH", "")
        py_path = str(self.site_dir) + (os.pathsep + existing_py if existing_py else "")
        env = {
            **os.environ,
            "FAKE_BIN": str(self.fake_bin),
            "PYTHONPATH": py_path,
            "FAKE_SCUTIL_FILE": str(self.scutil_file),
            "FAKE_SERVICE_ORDER_FILE": str(self.service_order_file),
            "FAKE_GETDNS_FILE": str(self.getdns_file),
            "FAKE_SETDNS_LOG": str(self.setdns_log),
            "FAKE_CALL_LOG": str(self.call_log),
            "FAKE_GETADDRINFO_STUB": "1",
            "MACOS_DNS_RESOLV_CONF": str(self.resolv_file),
            "MACOS_DNS_SETTLE_SECONDS": "0",
        }
        if extra_env:
            env.update(extra_env)
        return env

    def _launcher(self, record_shell_pid: bool = False) -> str:
        # Prepend FAKE_BIN inside Bash so Git Bash's own /ucrt64/bin:/usr/bin
        # cannot shadow stubs such as curl on Windows.
        pid_step = (
            'printf "%s\\n" "$$" > "${FAKE_SHELL_PID_FILE}.tmp"; '
            'mv "${FAKE_SHELL_PID_FILE}.tmp" "$FAKE_SHELL_PID_FILE"; '
            if record_shell_pid
            else ""
        )
        return (
            'fake_bin="$FAKE_BIN"; '
            'command -v cygpath >/dev/null 2>&1 && fake_bin="$(cygpath -u "$fake_bin")"; '
            'export PATH="$fake_bin:$PATH"; '
            + pid_step
            + 'exec bash "$1"'
        )

    def run_script(self, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [BASH, "-c", self._launcher(), "_", str(SCRIPT)],
            cwd=REPO_ROOT,
            env=self._build_env(extra_env),
            capture_output=True,
            text=True,
            timeout=60,
        )

    def start_script(
        self, shell_pid_file: Path, extra_env: dict[str, str] | None = None
    ) -> subprocess.Popen[str]:
        env = self._build_env({**(extra_env or {}), "FAKE_SHELL_PID_FILE": str(shell_pid_file)})
        return subprocess.Popen(
            [BASH, "-c", self._launcher(record_shell_pid=True), "_", str(SCRIPT)],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

    def setdns_calls(self) -> list[list[str]]:
        if not self.setdns_log.exists():
            return []
        return [
            json.loads(line)
            for line in self.setdns_log.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]

    def test_applies_public_dns_ahead_of_dhcp_and_verifies(self) -> None:
        res = self.run_script()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"]],
        )
        self.assertNotIn("##[warning]", res.stdout + res.stderr)
        self.assertIn(
            "macOS fallback DNS active and verified on 'Ethernet': 1.1.1.1 8.8.8.8 192.168.64.1",
            res.stdout,
        )
        calls = self.call_log.read_text(encoding="utf-8")
        self.assertIn("dscacheutil -flushcache", calls)
        self.assertIn("sudo killall -HUP mDNSResponder", calls)
        self.assertIn("curl https://static.rust-lang.org/dist/channel-rust-stable.toml.sha256", calls)
        self.assertIn("curl https://index.crates.io/config.json", calls)

    def test_recovers_when_default_vmnet_resolver_is_blacked_out(self) -> None:
        res = self.run_script({"FAKE_DIG_BLOCKED": "default"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"]],
        )
        self.assertNotIn("##[warning]", res.stdout + res.stderr)

    def test_invalid_overrides_leave_dns_unchanged(self) -> None:
        cases = {
            "MACOS_DNS_SETTLE_SECONDS": ("bogus", "-1", "1.5", "61", "99999999999999999999", ""),
            "MACOS_DNS_VERIFY_TIMEOUT_SECONDS": ("bogus", "0", "-1", "301", "08", ""),
            "MACOS_DNS_RESOLV_CONF": ("", str(self.root), "relative.conf", "bad\npath"),
        }
        for name, values in cases.items():
            for value in values:
                with self.subTest(name=name, value=value):
                    self.setdns_log.unlink(missing_ok=True)
                    res = self.run_script({name: value, "FAKE_SETTLE_SKIP": "1"})
                    self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                    self.assertEqual(self.setdns_calls(), [], res.stdout + res.stderr)
                    self.assertIn(f"Invalid {name}", res.stdout)
                    self.assertNotIn("active and verified", res.stdout)

    def test_invalid_resolver_file_encoding_leaves_dns_unchanged(self) -> None:
        self.resolv_file.write_bytes(b"\xff")
        res = self.run_script()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(self.setdns_calls(), [])
        self.assertIn("Invalid MACOS_DNS_RESOLV_CONF", res.stdout)

    def _make_symlink(self, target: Path, link_path: Path) -> None:
        try:
            os.symlink(target, link_path)
        except (OSError, NotImplementedError) as exc:
            self.skipTest(f"symlinks unavailable on this host: {exc}")

    def test_dangling_and_valid_symlink_resolv_conf_handling(self) -> None:
        dangling = self.root / "dangling-resolv.conf"
        self._make_symlink(self.root / "missing-resolv.conf", dangling)
        res = self.run_script({"MACOS_DNS_RESOLV_CONF": str(dangling)})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"]],
        )
        self.assertNotIn("Invalid MACOS_DNS_RESOLV_CONF", res.stdout)
        self.assertIn("active and verified", res.stdout)

        # Valid symlink to regular file: discovery must read through it when scutil is empty.
        self.setdns_log.unlink(missing_ok=True)
        self.scutil_file.write_text("DNS configuration\n", encoding="utf-8", newline="\n")
        valid_link = self.root / "valid-resolv.conf"
        self._make_symlink(self.resolv_file, valid_link)
        res_valid = self.run_script({"MACOS_DNS_RESOLV_CONF": str(valid_link)})
        self.assertEqual(res_valid.returncode, 0, res_valid.stdout + res_valid.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"]],
        )

        # Symlink pointing to a directory must still be rejected without mutation.
        self.setdns_log.unlink(missing_ok=True)
        dir_link = self.root / "dir-resolv.conf"
        self._make_symlink(self.root, dir_link)
        res_dir = self.run_script({"MACOS_DNS_RESOLV_CONF": str(dir_link)})
        self.assertEqual(res_dir.returncode, 0, res_dir.stdout + res_dir.stderr)
        self.assertEqual(self.setdns_calls(), [])
        self.assertIn("Invalid MACOS_DNS_RESOLV_CONF", res_dir.stdout)

    def test_accepts_timeout_boundaries_and_settle_upper_bound(self) -> None:
        for timeout in ("1", "300"):
            with self.subTest(timeout=timeout):
                self.setdns_log.unlink(missing_ok=True)
                res = self.run_script({
                    "MACOS_DNS_SETTLE_SECONDS": "60",
                    "MACOS_DNS_VERIFY_TIMEOUT_SECONDS": timeout,
                    "FAKE_SETTLE_SKIP": "1",
                    "FAKE_GETADDRINFO_FAIL": "1" if timeout == "1" else "0",
                })
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                self.assertEqual(
                    self.setdns_calls(),
                    [["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"]]
                    + ([["Ethernet", "Empty"]] if timeout == "1" else []),
                )
                self.assertNotIn("Invalid MACOS_DNS", res.stdout)
                self.assertIn("sleep 60", self.call_log.read_text(encoding="utf-8"))
                if timeout == "300":
                    self.assertIn("active and verified", res.stdout)

    def test_unexpected_post_mutation_exit_restores_dns(self) -> None:
        for static in (False, True):
            with self.subTest(static=static):
                self.setdns_log.unlink(missing_ok=True)
                if static:
                    self.getdns_file.write_text("10.0.0.53\n", encoding="utf-8")
                res = self.run_script({
                    "MACOS_DNS_SETTLE_SECONDS": "1",
                    "FAKE_SETTLE_ABORT": "1",
                })
                self.assertEqual(res.returncode, 23, res.stdout + res.stderr)
                self.assertEqual(
                    self.setdns_calls(),
                    [
                        ["Ethernet", "1.1.1.1", "8.8.8.8"]
                        + (["10.0.0.53"] if static else []) + ["192.168.64.1"],
                        ["Ethernet", "10.0.0.53" if static else "Empty"],
                    ],
                )
                self.assertIn("simulated unexpected settle failure", res.stderr)
                self.assertNotIn("active and verified", res.stdout)

    def test_unexpected_exit_fails_closed_when_cleanup_fails(self) -> None:
        for static in (False, True):
            with self.subTest(static=static):
                self.setdns_log.unlink(missing_ok=True)
                if static:
                    self.getdns_file.write_text("10.0.0.53\n", encoding="utf-8")
                res = self.run_script({
                    "MACOS_DNS_SETTLE_SECONDS": "1",
                    "FAKE_SETTLE_ABORT": "1",
                    "FAKE_SETDNS_FAIL_CALL": "2",
                })
                self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
                self.assertEqual(
                    self.setdns_calls()[-1], ["Ethernet", "10.0.0.53" if static else "Empty"]
                )
                self.assertEqual(len(self.setdns_calls()), 2)
                self.assertIn("##vso[task.logissue type=error]Failed to", res.stdout)
                self.assertNotIn("active and verified", res.stdout)

    def test_term_after_mutation_restores_dns_and_preserves_signal_status(self) -> None:
        res = self.run_script({
            "MACOS_DNS_SETTLE_SECONDS": "1",
            "FAKE_SETTLE_TERM": "1",
        })
        self.assertEqual(res.returncode, 143, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [
                ["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"],
                ["Ethernet", "Empty"],
            ],
        )
        self.assertIn("simulated cancellation after mutation", res.stderr)
        self.assertNotIn("active and verified", res.stdout)

    def _interrupt_during_verification(
        self, sig_name: str, expected_exit: int, expected_restore: list[str]
    ) -> None:
        shell_pid_file = self.root / f"shell-{sig_name}.pid"
        verifier_pid_file = self.root / f"verifier-{sig_name}.pid"
        proc = self.start_script(
            shell_pid_file,
            {
                "FAKE_GETADDRINFO_HANG": "1",
                "FAKE_GETADDRINFO_PID_FILE": str(verifier_pid_file),
                "MACOS_DNS_VERIFY_TIMEOUT_SECONDS": "60",
            },
        )
        verifier_pid: int | None = None
        eof_reached = False
        stdout = ""
        stderr = ""
        try:
            deadline = time.monotonic() + 30
            while not verifier_pid_file.exists() and time.monotonic() < deadline:
                self.assertIsNone(
                    proc.poll(),
                    "Script exited before reaching getaddrinfo verification",
                )
                time.sleep(0.05)
            self.assertTrue(verifier_pid_file.exists(), "Verifier PID file was never written")
            self.assertTrue(shell_pid_file.exists(), "Shell PID file was never written")
            shell_pid = shell_pid_file.read_text(encoding="utf-8").strip()
            verifier_pid = int(verifier_pid_file.read_text(encoding="utf-8").strip())

            subprocess.run(
                [BASH, "-c", 'kill -s "$1" "$2"', "_", sig_name, shell_pid],
                check=True,
                timeout=10,
            )
            rc = proc.wait(timeout=15)
            alive_after = _is_pid_alive(verifier_pid)
            try:
                stdout, stderr = proc.communicate(timeout=3)
                eof_reached = True
            except subprocess.TimeoutExpired:
                eof_reached = False
        finally:
            if verifier_pid is not None and _is_pid_alive(verifier_pid):
                _force_kill_pid(verifier_pid)
            if proc.poll() is None:
                proc.kill()
            if not eof_reached:
                stdout, stderr = proc.communicate(timeout=10)

        self.assertEqual(rc, expected_exit, stdout + stderr)
        self.assertFalse(
            alive_after,
            f"Python verifier (pid {verifier_pid}) survived SIG{sig_name} during run_bounded",
        )
        self.assertTrue(
            eof_reached,
            f"Output pipes stayed open after SIG{sig_name} (orphaned verifier process group)",
        )
        self.assertEqual(len(self.setdns_calls()), 2, stdout + stderr)
        self.assertEqual(self.setdns_calls()[-1], expected_restore, stdout + stderr)
        self.assertNotIn("active and verified", stdout)

    def test_sigint_during_verification_rolls_back_dns_and_kills_verifier(self) -> None:
        self._interrupt_during_verification("INT", 130, ["Ethernet", "Empty"])

    def test_sighup_during_verification_restores_static_dns_and_kills_verifier(self) -> None:
        self.getdns_file.write_text("10.0.0.53\n", encoding="utf-8", newline="\n")
        self._interrupt_during_verification("HUP", 129, ["Ethernet", "10.0.0.53"])

    def test_sigint_during_curl_after_run_bounded_still_rolls_back_dns(self) -> None:
        res = self.run_script({"FAKE_CURL_INT": "1"})
        self.assertEqual(res.returncode, 130, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [
                ["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"],
                ["Ethernet", "Empty"],
            ],
        )
        self.assertIn("simulated SIGINT during curl verification", res.stderr)
        self.assertNotIn("active and verified", res.stdout)

    def test_partial_candidate_reachability_uses_only_working_resolver(self) -> None:
        res = self.run_script({"FAKE_DIG_BLOCKED": "1.1.1.1"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "8.8.8.8", "192.168.64.1"]],
        )
        self.assertIn("Candidate DNS 1.1.1.1 did not answer UDP port 53", res.stdout)

    def test_fails_open_when_all_external_dns_blocked(self) -> None:
        res = self.run_script({"FAKE_DIG_BLOCKED": "1.1.1.1 8.8.8.8"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(self.setdns_calls(), [])
        self.assertIn("No external UDP/53 DNS servers reachable", res.stdout)

    def test_rolls_back_to_dhcp_empty_when_post_change_curl_fails(self) -> None:
        res = self.run_script({"FAKE_CURL_FAIL": "1"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [
                ["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"],
                ["Ethernet", "Empty"],
            ],
        )
        self.assertIn("rolling back 'Ethernet' to DHCP DNS", res.stdout)

    def test_rolls_back_to_original_static_dns_when_getaddrinfo_fails(self) -> None:
        self.service_order_file.write_text(
            "(1) Thunderbolt Ethernet\n(Hardware Port: Thunderbolt, Device: en0)\n",
            encoding="utf-8",
            newline="\n",
        )
        self.getdns_file.write_text("10.0.0.53\n10.0.0.54\n", encoding="utf-8", newline="\n")
        self.scutil_file.write_text(
            "DNS configuration\n\nresolver #1\n  nameserver[0] : 10.0.0.53\n  nameserver[1] : 10.0.0.54\n",
            encoding="utf-8",
            newline="\n",
        )
        res = self.run_script({"FAKE_GETADDRINFO_FAIL": "1"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [
                ["Thunderbolt Ethernet", "1.1.1.1", "8.8.8.8", "10.0.0.53", "10.0.0.54"],
                ["Thunderbolt Ethernet", "10.0.0.53", "10.0.0.54"],
            ],
        )
        self.assertIn("restoring original DNS servers on 'Thunderbolt Ethernet'", res.stdout)

    def test_fails_closed_when_dhcp_rollback_fails(self) -> None:
        res = self.run_script({"FAKE_CURL_FAIL": "1", "FAKE_SETDNS_FAIL_CALL": "2"})
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [
                ["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"],
                ["Ethernet", "Empty"],
            ],
        )
        self.assertIn(
            "##vso[task.logissue type=error]Failed to roll back 'Ethernet' to DHCP DNS",
            res.stdout,
        )

    def test_fails_closed_when_static_rollback_fails(self) -> None:
        self.service_order_file.write_text(
            "(1) Thunderbolt Ethernet\n(Hardware Port: Thunderbolt, Device: en0)\n",
            encoding="utf-8",
            newline="\n",
        )
        self.getdns_file.write_text("10.0.0.53\n10.0.0.54\n", encoding="utf-8", newline="\n")
        self.scutil_file.write_text(
            "DNS configuration\n\nresolver #1\n  nameserver[0] : 10.0.0.53\n  nameserver[1] : 10.0.0.54\n",
            encoding="utf-8",
            newline="\n",
        )
        res = self.run_script({"FAKE_GETADDRINFO_FAIL": "1", "FAKE_SETDNS_FAIL_CALL": "2"})
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [
                ["Thunderbolt Ethernet", "1.1.1.1", "8.8.8.8", "10.0.0.53", "10.0.0.54"],
                ["Thunderbolt Ethernet", "10.0.0.53", "10.0.0.54"],
            ],
        )
        self.assertIn(
            "##vso[task.logissue type=error]Failed to restore original DNS servers on 'Thunderbolt Ethernet'",
            res.stdout,
        )

    def test_deduplicates_existing_dns_and_falls_back_to_resolv_conf(self) -> None:
        self.scutil_file.write_text("DNS configuration\n", encoding="utf-8", newline="\n")
        self.resolv_file.write_text(
            "nameserver 8.8.8.8\nnameserver 192.168.64.1\n",
            encoding="utf-8",
            newline="\n",
        )
        res = self.run_script()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"]],
        )

    def test_fails_open_when_sudo_denied(self) -> None:
        res = self.run_script({"FAKE_SUDO_FAIL": "1"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(self.setdns_calls(), [])
        self.assertIn("sudo networksetup -setdnsservers failed", res.stdout)

    def test_fails_open_when_no_active_network_service(self) -> None:
        self.service_order_file.write_text(
            "(*) Ethernet\n(Hardware Port: Ethernet, Device: en0)\n",
            encoding="utf-8",
            newline="\n",
        )
        res = self.run_script()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(self.setdns_calls(), [])
        self.assertIn("No active macOS network service found", res.stdout)

    def test_fails_open_without_mutating_dns_when_getdnsservers_fails(self) -> None:
        self.getdns_file.write_text(
            "Ethernet is not a recognized network service.\n",
            encoding="utf-8",
            newline="\n",
        )
        res = self.run_script({"FAKE_GETDNS_EXIT": "1", "FAKE_CURL_FAIL": "1"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(self.setdns_calls(), [])
        self.assertIn(
            "networksetup -getdnsservers 'Ethernet' failed; leaving DNS unchanged.",
            res.stdout,
        )

    def test_fails_open_without_mutating_dns_when_getdnsservers_returns_non_ip(self) -> None:
        self.getdns_file.write_text(
            "Error: unable to read preferences\n",
            encoding="utf-8",
            newline="\n",
        )
        res = self.run_script({"FAKE_GETDNS_EXIT": "0", "FAKE_CURL_FAIL": "1"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(self.setdns_calls(), [])
        self.assertIn(
            "Unrecognized output from networksetup -getdnsservers 'Ethernet'; leaving DNS unchanged.",
            res.stdout,
        )

    def test_ignores_non_ip_tokens_in_scutil_existing_dns(self) -> None:
        self.scutil_file.write_text(
            "DNS configuration\n\nresolver #1\n"
            "  nameserver[0] : (invalid-token)\n"
            "  nameserver[1] : 192.168.64.1\n",
            encoding="utf-8",
            newline="\n",
        )
        res = self.run_script()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"]],
        )

    def test_preserves_static_dns_when_scutil_and_resolv_conf_fail(self) -> None:
        self.scutil_file.write_text("", encoding="utf-8", newline="\n")
        self.resolv_file.unlink()
        self.getdns_file.write_text("10.0.0.53\n10.0.0.54\n", encoding="utf-8", newline="\n")
        res = self.run_script()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "1.1.1.1", "8.8.8.8", "10.0.0.53", "10.0.0.54"]],
        )

    def test_bounds_stalled_getaddrinfo_verification_and_rolls_back(self) -> None:
        res = self.run_script(
            {
                "FAKE_GETADDRINFO_HANG": "1",
                "MACOS_DNS_VERIFY_TIMEOUT_SECONDS": "2",
            }
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [
                ["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"],
                ["Ethernet", "Empty"],
            ],
        )
        self.assertIn("rolling back 'Ethernet' to DHCP DNS", res.stdout)
        calls = self.call_log.read_text(encoding="utf-8")
        self.assertNotIn("curl https://", calls)


class PreCheckoutDnsTests(unittest.TestCase):
    def setUp(self) -> None:
        template = CHECKOUT.read_text(encoding="utf-8")
        self.code = textwrap.dedent(template.split("    python3 - <<'PY'\n", 1)[1].split("    PY\n", 1)[0])

    def execute(self, lookups, *, configured=None, blocked=False, fail_set=None):
        lookups = iter(lookups)
        self.calls = []
        self.setters = []

        def run(args, **kwargs):
            self.calls.append(args)
            self.assertEqual(kwargs, dict(check=args[0] not in (sys.executable, "dig"),
                                         capture_output=True, text=True, timeout=20))
            output = ""
            if args[0] == sys.executable:
                # The actual resolver runs in a killable child, not this test process.
                self.assertEqual(args[1:], (
                    "-c",
                    "import socket; "
                    "[socket.getaddrinfo(h, 443, type=socket.SOCK_STREAM) "
                    "for h in ('github.com', 'sqlclientdrivers.visualstudio.com')]",
                ))
                outcome = next(lookups)
                if outcome == "timeout":
                    raise subprocess.TimeoutExpired(args, 20)
                return subprocess.CompletedProcess(args, 0 if outcome else 1, "", "DNS unavailable" if not outcome else "")
            if args[:3] == ("route", "-n", "get"):
                output = "interface: en0\n"
            elif args == ("networksetup", "-listnetworkserviceorder"):
                output = DEFAULT_SERVICE_ORDER
            elif args == ("networksetup", "-getdnsservers", "Ethernet"):
                output = configured if configured is not None else "There aren't any DNS Servers set on Ethernet.\n"
            elif args == ("dscacheutil", "-flushcache"):
                pass
            elif args[0] == "dig":
                self.assertIn(args[-3], ("@1.1.1.1", "@8.8.8.8"))
                self.assertEqual(args[-2:], ("github.com", "A"))
                return subprocess.CompletedProcess(args, 9 if blocked else 0, "" if blocked else "140.82.112.4\n", "")
            elif args[:4] == ("sudo", "-n", "networksetup", "-setdnsservers"):
                self.setters.append(args[4:])
                if len(self.setters) == fail_set:
                    raise subprocess.CalledProcessError(1, args)
                if len(self.setters) == 1 and fail_set == "interrupt":
                    raise SystemExit(143)
            else:
                self.fail(f"Unexpected command: {args}")
            return subprocess.CompletedProcess(args, 0, output, "")

        with (
            mock.patch("subprocess.run", side_effect=run),
            mock.patch.object(Path, "read_text", return_value="nameserver 192.168.64.1\n"),
            mock.patch("signal.SIGHUP", 1, create=True),
            mock.patch("signal.signal", return_value=signal.SIG_DFL),
            mock.patch("builtins.print"),
        ):
            # Execute the inline program with only OS commands available.
            exec(compile(self.code, str(CHECKOUT), "exec"), {"__name__": "__main__"})

    def test_healthy_dns_is_not_changed_on_repeated_runs(self):
        for _ in range(2):
            self.execute([True])
            self.assertEqual(len(self.calls), 1)
            self.assertEqual(self.setters, [])

    def test_broken_or_timed_out_dns_is_repaired_before_checkout(self):
        for initial in (False, "timeout"):
            with self.subTest(initial=initial):
                self.execute([initial, True])
                self.assertEqual(self.setters, [("Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1")])
                self.assertEqual(self.calls[0][0], sys.executable)
                self.assertEqual(self.calls[-1][0], sys.executable)

    def test_static_dns_is_preserved(self):
        self.execute([False, True], configured="9.9.9.9\n")
        self.assertEqual(self.setters, [("Ethernet", "1.1.1.1", "8.8.8.8", "9.9.9.9")])

    def test_failed_or_timed_out_verification_restores_dhcp_or_static_dns(self):
        for configured, restored in ((None, "Empty"), ("9.9.9.9\n", "9.9.9.9")):
            for verification in (False, "timeout"):
                with self.subTest(configured=configured, verification=verification):
                    with self.assertRaisesRegex(RuntimeError, "did not restore"):
                        self.execute([False, verification], configured=configured)
                    self.assertEqual(len(self.setters), 2)
                    self.assertEqual(self.setters[-1], ("Ethernet", restored))

    def test_unreachable_public_dns_does_not_change_network_configuration(self):
        with self.assertRaisesRegex(RuntimeError, "No public DNS resolver reachable"):
            self.execute([False], blocked=True)
        self.assertEqual(self.setters, [])

    def test_failed_or_interrupted_mutation_restores_dns(self):
        for failure, error in ((1, subprocess.CalledProcessError), ("interrupt", SystemExit)):
            with self.subTest(failure=failure):
                with self.assertRaises(error):
                    self.execute([False], fail_set=failure)
                self.assertEqual(self.setters[-1], ("Ethernet", "Empty"))
                self.assertEqual(len(self.setters), 2)

    def test_rollback_failure_is_not_reported_as_success(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.execute([False, False], fail_set=2)
        self.assertEqual(len(self.setters), 2)


class HostedMacosWiringTests(unittest.TestCase):
    EXPECTED_CMD = "template: checkout-macos.yml"
    # Documented exclusions: map (repo-relative posix path, job name) -> reason.
    # Keep empty unless a hosted macOS job intentionally skips DNS setup.
    ALLOWLIST: dict[tuple[str, str], str] = {}

    def _assert_all_wired(
        self,
        discovered: list[dict[str, object]],
        allowlist: dict[tuple[str, str], str] | None = None,
    ) -> None:
        excluded = self.ALLOWLIST if allowlist is None else allowlist
        found_keys = {(str(entry["file"]), str(entry["job"])) for entry in discovered}
        stale = sorted(set(excluded) - found_keys)
        self.assertEqual(stale, [], f"Stale allowlist entries not found in .pipeline/: {stale}")
        self.assertGreater(len(discovered), 0, "Expected at least one hosted macOS job")

        failures: list[str] = []
        for entry in discovered:
            key = (str(entry["file"]), str(entry["job"]))
            if key in excluded:
                continue
            if entry["first_script"] != self.EXPECTED_CMD:
                failures.append(
                    f"{key[0]}::{key[1]} ({entry['vm_image']}): "
                    f"first step is {entry['first_script']!r}, expected {self.EXPECTED_CMD!r}"
                )
            if entry["continue_on_error"]:
                failures.append(f"{key[0]}::{key[1]}: DNS step must not set continueOnError: true")
        self.assertEqual(failures, [], "\n".join(failures))

    def test_every_hosted_macos_job_in_pipeline_wires_dns_step_first(self) -> None:
        discovered = _discover_hosted_macos_jobs(REPO_ROOT / ".pipeline", REPO_ROOT)
        self._assert_all_wired(discovered)
        # Sanity check: ensure the scanner actually found both validation and OneBranch files.
        files = {str(entry["file"]) for entry in discovered}
        self.assertIn(".pipeline/templates/validation-stages.yml", files)
        self.assertIn(".pipeline/OneBranch/stages.yml", files)
        self.assertIn(".pipeline/OneBranch/mssql-sqlcmd-jobs.yml", files)
        self.assertIn(".pipeline/OneBranch/PublishFeeds-Sandbox.yml", files)

    def test_probe_urls_do_not_hardcode_numeric_rust_channel(self) -> None:
        text = SCRIPT.read_text(encoding="utf-8")
        self.assertIn("https://static.rust-lang.org/dist/channel-rust-stable.toml.sha256", text)
        self.assertIsNone(
            re.search(r"channel-rust-\d+\.\d+", text),
            "configure-macos-dns.sh must not hard-code a numeric Rust toolchain channel",
        )

    def test_scanner_catches_unwired_direct_and_template_macos_jobs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pipe = root / ".pipeline"
            (pipe / "templates").mkdir(parents=True)
            (pipe / "templates" / "unwired-steps.yml").write_text(
                "steps:\n- script: echo no-dns-here\n",
                encoding="utf-8",
                newline="\n",
            )
            (pipe / "sample.yml").write_text(
                """\
jobs:
- job: Linux_Ignored
  pool:
    vmImage: ubuntu-latest
  steps:
  - script: echo linux
- job: Direct_Unwired
  pool:
    name: Azure Pipelines
    vmImage: macOS-15
  steps:
  - script: echo build
- job: Template_Unwired
  pool:
    name: Azure Pipelines
    vmImage: macOS-latest
  steps:
  - template: templates/unwired-steps.yml
- job: ContinueOnError_Bad
  pool:
    name: Azure Pipelines
    vmImage: macOS-14
  steps:
  - script: bash .pipeline/scripts/configure-macos-dns.sh
    continueOnError: true
""",
                encoding="utf-8",
                newline="\n",
            )
            discovered = _discover_hosted_macos_jobs(pipe, root)
            names = [str(entry["job"]) for entry in discovered]
            self.assertEqual(names, ["Direct_Unwired", "Template_Unwired", "ContinueOnError_Bad"])
            with self.assertRaises(AssertionError) as ctx:
                self._assert_all_wired(discovered, allowlist={})
            msg = str(ctx.exception)
            self.assertIn("Direct_Unwired", msg)
            self.assertIn("Template_Unwired", msg)
            self.assertIn("ContinueOnError_Bad", msg)
            # Allowing all 3 passes, whereas a stale allowlist entry fails.
            self._assert_all_wired(
                discovered,
                allowlist={
                    (".pipeline/sample.yml", "Direct_Unwired"): "synthetic",
                    (".pipeline/sample.yml", "Template_Unwired"): "synthetic",
                    (".pipeline/sample.yml", "ContinueOnError_Bad"): "synthetic",
                },
            )
            with self.assertRaises(AssertionError):
                self._assert_all_wired(
                    discovered,
                    allowlist={(".pipeline/sample.yml", "NonExistent"): "stale"},
                )


if __name__ == "__main__":
    unittest.main()
