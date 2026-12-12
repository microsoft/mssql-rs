# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Unit and wiring tests for .pipeline/scripts/configure-macos-dns.sh.

Runs under `python3 -m unittest discover -s .pipeline/scripts -p 'test_*.py'`
in Build_Linux without external dependencies (stdlib only).
"""

from __future__ import annotations

import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
SCRIPT = HERE / "configure-macos-dns.sh"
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
with open(os.environ["FAKE_SETDNS_LOG"], "a", encoding="utf-8") as fh:
    fh.write(json.dumps(sys.argv[1:]) + "\\n")
' "$@"
    exit "${FAKE_SETDNS_EXIT:-0}"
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
if [ "${FAKE_CURL_FAIL:-0}" = "1" ]; then
  exit 6
fi
echo "  curl OK   $url http=200 dns=0.004s total=0.030s"
"""

SITECUSTOMIZE = """\
import os, socket, time
_orig_getaddrinfo = socket.getaddrinfo
def _fake_getaddrinfo(host, port, *args, **kwargs):
    if os.environ.get("FAKE_GETADDRINFO_HANG") == "1":
        time.sleep(60)
    if os.environ.get("FAKE_GETADDRINFO_FAIL") == "1":
        raise socket.gaierror(8, "nodename nor servname provided, or not known")
    if os.environ.get("FAKE_GETADDRINFO_STUB") == "1":
        return [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("151.101.66.137", port))]
    return _orig_getaddrinfo(host, port, *args, **kwargs)
socket.getaddrinfo = _fake_getaddrinfo
"""


def _write_exec(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8", newline="\n")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _extract_job_first_step(yaml_text: str, job_name: str) -> tuple[str | None, bool]:
    """Return (first step script value, continueOnError) for a named job block."""
    lines = yaml_text.splitlines()
    job_re = re.compile(rf"^(\s*)-\s+job:\s+{re.escape(job_name)}\s*$")
    job_indent = None
    steps_indent = None
    in_first_step = False
    first_step_indent = None
    script_val = None
    continue_on_error = False

    for line in lines:
        if job_indent is None:
            m = job_re.match(line)
            if m:
                job_indent = len(m.group(1))
            continue

        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        if indent <= job_indent:
            break

        if steps_indent is None:
            if stripped == "steps:":
                steps_indent = indent
            continue

        if not in_first_step:
            if indent < steps_indent:
                break
            if indent == steps_indent and not stripped.startswith("- "):
                break
            if stripped.startswith("- "):
                in_first_step = True
                first_step_indent = indent
                m_s = re.match(r"^-\s+script:\s*(.+)$", stripped)
                if m_s:
                    script_val = m_s.group(1).strip().strip("'\"")
            continue

        if indent <= first_step_indent:
            break
        if stripped.startswith("continueOnError:"):
            continue_on_error = stripped.split(":", 1)[1].strip().lower() == "true"

    return script_val, continue_on_error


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

    def run_script(self, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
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
        # Prepend FAKE_BIN inside Bash so Git Bash's own /ucrt64/bin:/usr/bin
        # cannot shadow stubs such as curl on Windows.
        launcher = (
            'fake_bin="$FAKE_BIN"; '
            'command -v cygpath >/dev/null 2>&1 && fake_bin="$(cygpath -u "$fake_bin")"; '
            'export PATH="$fake_bin:$PATH"; '
            'exec bash "$1"'
        )
        return subprocess.run(
            [BASH, "-c", launcher, "_", str(SCRIPT)],
            cwd=REPO_ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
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
        self.assertIn("curl https://static.rust-lang.org/dist/channel-rust-1.99.toml.sha256", calls)
        self.assertIn("curl https://index.crates.io/config.json", calls)

    def test_recovers_when_default_vmnet_resolver_is_blacked_out(self) -> None:
        res = self.run_script({"FAKE_DIG_BLOCKED": "default"})
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            self.setdns_calls(),
            [["Ethernet", "1.1.1.1", "8.8.8.8", "192.168.64.1"]],
        )
        self.assertNotIn("##[warning]", res.stdout + res.stderr)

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


class HostedMacosWiringTests(unittest.TestCase):
    EXPECTED_CMD = "bash .pipeline/scripts/configure-macos-dns.sh"

    def test_validation_macos_jobs_wire_dns_step_first(self) -> None:
        stages_text = (REPO_ROOT / ".pipeline" / "templates" / "validation-stages.yml").read_text(
            encoding="utf-8"
        )
        for job_name in ("Build_MacOS", "Test_MacOS"):
            with self.subTest(job=job_name):
                first_script, cont = _extract_job_first_step(stages_text, job_name)
                self.assertEqual(first_script, self.EXPECTED_CMD)
                self.assertFalse(cont)

    def test_mssql_python_macos_template_wires_dns_step_first(self) -> None:
        text = (
            REPO_ROOT / ".pipeline" / "templates" / "test-mssql-python-macos-template.yml"
        ).read_text(encoding="utf-8")
        # Wrap as a synthetic job block to reuse the same indentation parser.
        wrapped = "- job: synthetic\n" + "\n".join("  " + ln for ln in text.splitlines()) + "\n"
        first_script, cont = _extract_job_first_step(wrapped, "synthetic")
        self.assertEqual(first_script, self.EXPECTED_CMD)
        self.assertFalse(cont)

    def test_onebranch_hosted_macos_job_wires_dns_step_first(self) -> None:
        text = (REPO_ROOT / ".pipeline" / "OneBranch" / "stages.yml").read_text(encoding="utf-8")
        first_script, cont = _extract_job_first_step(text, "MacOS_universal2")
        self.assertEqual(first_script, self.EXPECTED_CMD)
        self.assertFalse(cont)


if __name__ == "__main__":
    unittest.main()
