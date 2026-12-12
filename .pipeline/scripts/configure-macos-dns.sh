#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Probes outbound DNS on Microsoft-hosted macOS runners and, when reachable,
# configures public fallback resolvers (1.1.1.1, 8.8.8.8) ahead of the existing
# DHCP-assigned DNS server(s) via `networksetup -setdnsservers`.
# Fails open and restores DHCP DNS if post-change verification fails.

set -euo pipefail

CANDIDATE_DNS=("1.1.1.1" "8.8.8.8")
PROBE_HOSTS=(
  "static.rust-lang.org"
  "index.crates.io"
  "github.com"
  "pkgs.dev.azure.com"
  "sqlclientdrivers.visualstudio.com"
  "pypi.org"
  "mcr.microsoft.com"
)

echo "##[group]macOS DNS environment (before)"
echo "Host: $(hostname) | OS: $(sw_vers -productName 2>/dev/null || uname -s) $(sw_vers -productVersion 2>/dev/null || uname -r) ($(uname -m)) | UTC: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "--- /etc/resolv.conf ---"
cat /etc/resolv.conf 2>/dev/null || echo "(missing)"
echo "--- scutil --dns ---"
scutil --dns 2>/dev/null || true
echo "--- networksetup -listnetworkserviceorder ---"
networksetup -listnetworkserviceorder 2>/dev/null || true
echo "##[endgroup]"

# Resolve primary default-route interface -> active macOS Network Service name,
# and extract existing resolver #1 nameservers from scutil --dns / resolv.conf.
read_network_state() {
  python3 - <<'PY'
import re, subprocess, sys

def run(*cmd):
    p = subprocess.run(cmd, capture_output=True, text=True)
    return p.stdout if p.returncode == 0 else ""

route_out = run("route", "-n", "get", "default")
m_if = re.search(r"interface:\s*(\S+)", route_out)
primary_if = m_if.group(1) if m_if else ""

order_out = run("networksetup", "-listnetworkserviceorder")
services = []
cur_name = None
cur_disabled = False
for line in order_out.splitlines():
    m_hdr = re.match(r"^\((\*|\d+)\)\s+(.+?)\s*$", line)
    if m_hdr:
        cur_disabled = (m_hdr.group(1) == "*")
        cur_name = m_hdr.group(2)
        continue
    m_dev = re.search(r"Device:\s*([^,\)]+)", line)
    if m_dev and cur_name is not None:
        services.append((cur_name, m_dev.group(1).strip(), cur_disabled))
        cur_name = None

selected = ""
for name, dev, disabled in services:
    if not disabled and primary_if and dev == primary_if:
        selected = name
        break
if not selected:
    for name, dev, disabled in services:
        if not disabled and dev.startswith("en"):
            selected = name
            break

scutil_out = run("scutil", "--dns")
existing = []
in_resolver1 = False
for line in scutil_out.splitlines():
    if "DNS configuration (for scoped queries)" in line:
        break
    if re.match(r"^\s*resolver #1\b", line):
        in_resolver1 = True
        continue
    if in_resolver1 and re.match(r"^\s*resolver #\d+\b", line):
        break
    if in_resolver1:
        m_ns = re.match(r"^\s*nameserver\[\d+\]\s*:\s*(\S+)", line)
        if m_ns and m_ns.group(1) not in existing:
            existing.append(m_ns.group(1))

if not existing:
    try:
        with open("/etc/resolv.conf", encoding="utf-8") as fh:
            for line in fh:
                m_ns = re.match(r"^\s*nameserver\s+(\S+)", line)
                if m_ns and m_ns.group(1) not in existing:
                    existing.append(m_ns.group(1))
    except OSError:
        pass

print(f"PRIMARY_IF={primary_if}")
print(f"SERVICE={selected}")
print(f"EXISTING_DNS={' '.join(existing)}")
PY
}

PRIMARY_IF=""
SERVICE=""
EXISTING_DNS=""
while IFS='=' read -r k v; do
  case "$k" in
    PRIMARY_IF) PRIMARY_IF="$v" ;;
    SERVICE) SERVICE="$v" ;;
    EXISTING_DNS) EXISTING_DNS="$v" ;;
  esac
done < <(read_network_state)

echo "Detected primary interface: '${PRIMARY_IF:-none}', service: '${SERVICE:-none}', existing DNS: '${EXISTING_DNS:-none}'"
if [ -n "$SERVICE" ]; then
  echo "networksetup -getdnsservers '$SERVICE':"
  networksetup -getdnsservers "$SERVICE" 2>&1 || true
fi

probe_resolver() {
  local label="$1"
  local server_arg="$2"
  local proto_arg="$3"
  local host="$4"
  local out status qtime answers
  if [ -n "$server_arg" ]; then
    out="$(dig $proto_arg +time=3 +tries=1 +noall +comments +answer +stats "@$server_arg" "$host" A 2>&1 || true)"
  else
    out="$(dig $proto_arg +time=3 +tries=1 +noall +comments +answer +stats "$host" A 2>&1 || true)"
  fi
  status="$(printf '%s\n' "$out" | sed -n 's/.*status: \([A-Z]*\).*/\1/p' | head -n1)"
  qtime="$(printf '%s\n' "$out" | sed -n 's/.*Query time: //p' | head -n1)"
  answers="$(printf '%s\n' "$out" | awk '$4 == "A" {print $5}' | paste -sd',' -)"
  if [ -z "$status" ]; then
    status="$(printf '%s\n' "$out" | grep -m1 '^;;' || echo 'no-response')"
  fi
  printf '  %-8s %-3s %-35s status=%-12s time=%-10s ips=%s\n' \
    "$label" "${proto_arg:-udp}" "$host" "${status:-unknown}" "${qtime:-n/a}" "${answers:-none}"
  [ "$status" = "NOERROR" ] && [ -n "$answers" ]
}

echo "##[group]Probing default and candidate upstream DNS servers (UDP & TCP)"
for host in "${PROBE_HOSTS[@]}"; do
  probe_resolver "default" "" "" "$host" || true
done

REACHABLE_DNS=()
for dns in "${CANDIDATE_DNS[@]}"; do
  udp_ok=0
  tcp_ok=0
  if probe_resolver "$dns" "$dns" "" "static.rust-lang.org"; then
    udp_ok=1
  fi
  if probe_resolver "$dns" "$dns" "+tcp" "static.rust-lang.org"; then
    tcp_ok=1
  fi
  for host in "index.crates.io" "github.com" "pkgs.dev.azure.com" "sqlclientdrivers.visualstudio.com"; do
    probe_resolver "$dns" "$dns" "" "$host" || true
  done
  if [ "$udp_ok" -eq 1 ]; then
    REACHABLE_DNS+=("$dns")
  else
    echo "##[warning]Candidate DNS $dns did not answer UDP port 53 (tcp_ok=$tcp_ok)"
  fi
done
echo "##[endgroup]"

if [ -z "$SERVICE" ]; then
  echo "##[warning]No active macOS network service found; leaving DNS unchanged."
  exit 0
fi

if [ "${#REACHABLE_DNS[@]}" -eq 0 ]; then
  echo "##[warning]No external UDP/53 DNS servers reachable from this runner; leaving DHCP DNS unchanged."
  exit 0
fi

# Build final server list: reachable public resolvers first, then existing DHCP
# servers as fallback (deduplicated).
TARGET_DNS=()
add_unique() {
  local candidate="$1" item
  if [ "${#TARGET_DNS[@]}" -gt 0 ]; then
    for item in "${TARGET_DNS[@]}"; do
      [ "$item" = "$candidate" ] && return 0
    done
  fi
  TARGET_DNS+=("$candidate")
}

for dns in "${REACHABLE_DNS[@]}"; do
  add_unique "$dns"
done
for dns in $EXISTING_DNS; do
  add_unique "$dns"
done

echo "Applying DNS servers on '$SERVICE': ${TARGET_DNS[*]}"
if ! sudo -n networksetup -setdnsservers "$SERVICE" "${TARGET_DNS[@]}"; then
  echo "##[warning]sudo networksetup -setdnsservers failed; leaving DNS unchanged."
  exit 0
fi

dscacheutil -flushcache 2>/dev/null || true
sudo -n killall -HUP mDNSResponder 2>/dev/null || true
sleep 1

echo "##[group]macOS DNS environment (after)"
echo "--- networksetup -getdnsservers '$SERVICE' ---"
networksetup -getdnsservers "$SERVICE" 2>&1 || true
echo "--- /etc/resolv.conf ---"
cat /etc/resolv.conf 2>/dev/null || true
echo "--- scutil --dns ---"
scutil --dns 2>/dev/null || true
echo "##[endgroup]"

# Verify OS getaddrinfo resolution + HTTPS reachability; roll back to DHCP if broken.
echo "Verifying OS resolver and HTTPS connectivity after DNS change..."
verify_ok=1
if ! python3 - "${PROBE_HOSTS[@]}" <<'PY'
import socket, sys, time
failed = []
for host in sys.argv[1:]:
    t0 = time.monotonic()
    try:
        infos = socket.getaddrinfo(host, 443, type=socket.SOCK_STREAM)
        ips = sorted({i[4][0] for i in infos})
        ms = (time.monotonic() - t0) * 1000.0
        print(f"  getaddrinfo OK   {host:35s} {ms:6.1f}ms -> {', '.join(ips[:4])}")
    except Exception as exc:
        ms = (time.monotonic() - t0) * 1000.0
        print(f"  getaddrinfo FAIL {host:35s} {ms:6.1f}ms -> {exc}")
        failed.append(host)
sys.exit(1 if failed else 0)
PY
then
  verify_ok=0
fi

for url in \
  "https://static.rust-lang.org/dist/channel-rust-1.99.toml.sha256" \
  "https://index.crates.io/config.json"; do
  if curl -fsSI --max-time 10 -o /dev/null -w "  curl OK   $url http=%{http_code} dns=%{time_namelookup}s total=%{time_total}s\n" "$url"; then
    :
  else
    echo "  curl FAIL $url"
    verify_ok=0
  fi
done

if [ "$verify_ok" -ne 1 ]; then
  echo "##[warning]Post-change DNS verification failed; rolling back '$SERVICE' to DHCP DNS."
  sudo -n networksetup -setdnsservers "$SERVICE" Empty || true
  dscacheutil -flushcache 2>/dev/null || true
  sudo -n killall -HUP mDNSResponder 2>/dev/null || true
  exit 0
fi

echo "macOS fallback DNS active and verified on '$SERVICE': ${TARGET_DNS[*]}"
