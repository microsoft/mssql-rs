#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Probes outbound DNS on Microsoft-hosted macOS runners and, when reachable,
# configures public fallback resolvers (1.1.1.1, 8.8.8.8) ahead of the existing
# DHCP-assigned DNS server(s) via `networksetup -setdnsservers`.
# Fails open when rollback succeeds after verification failure; exits non-zero
# if rollback itself fails so downstream steps never run on unverified DNS.

set -euo pipefail

# shellcheck source=.pipeline/scripts/run-bounded.sh
. "$(dirname "$0")/run-bounded.sh"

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
RESOLV_CONF="${MACOS_DNS_RESOLV_CONF-/etc/resolv.conf}"
SETTLE_SECONDS="${MACOS_DNS_SETTLE_SECONDS-1}"
VERIFY_TIMEOUT_SECONDS="${MACOS_DNS_VERIFY_TIMEOUT_SECONDS-20}"

for cmd in dig networksetup scutil route python3 sudo curl; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "##[warning]Required command '$cmd' not found; leaving macOS DNS unchanged."
    exit 0
  fi
done

if ! python3 - "$SETTLE_SECONDS" "$VERIFY_TIMEOUT_SECONDS" "$RESOLV_CONF" <<'PY'
import os, re, sys

for name, value, minimum, maximum in (
    ("MACOS_DNS_SETTLE_SECONDS", sys.argv[1], 0, 60),
    ("MACOS_DNS_VERIFY_TIMEOUT_SECONDS", sys.argv[2], 1, 300),
):
    if not re.fullmatch(r"0|[1-9][0-9]{0,2}", value) or not minimum <= int(value) <= maximum:
        print(f"##[warning]Invalid {name}: expected a decimal integer {minimum}..{maximum}; leaving DNS unchanged.")
        sys.exit(1)

path = sys.argv[3]
if not os.path.isabs(path) or "\n" in path or "\r" in path:
    print("##[warning]Invalid MACOS_DNS_RESOLV_CONF: expected an absolute file path; leaving DNS unchanged.")
    sys.exit(1)
if os.path.exists(path):
    try:
        if not os.path.isfile(path):
            raise OSError("not a regular file")
        with open(path, encoding="utf-8") as fh:
            fh.read()
    except (OSError, UnicodeError) as exc:
        print(f"##[warning]Invalid MACOS_DNS_RESOLV_CONF: {exc}; leaving DNS unchanged.")
        sys.exit(1)
PY
then
  exit 0
fi

echo "##[group]macOS DNS environment (before)"
echo "Host: $(hostname) | OS: $(sw_vers -productName 2>/dev/null || uname -s) $(sw_vers -productVersion 2>/dev/null || uname -r) ($(uname -m)) | UTC: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "--- $RESOLV_CONF ---"
cat "$RESOLV_CONF" 2>/dev/null || echo "(missing)"
echo "--- scutil --dns ---"
scutil --dns 2>/dev/null || true
echo "--- networksetup -listnetworkserviceorder ---"
networksetup -listnetworkserviceorder 2>/dev/null || true
echo "##[endgroup]"

# Resolve primary default-route interface -> active macOS Network Service name,
# and extract existing resolver #1 nameservers from scutil --dns / resolv.conf.
read_network_state() {
  local route_out order_out scutil_out
  route_out="$(route -n get default 2>/dev/null || true)"
  order_out="$(networksetup -listnetworkserviceorder 2>/dev/null || true)"
  scutil_out="$(scutil --dns 2>/dev/null || true)"
  ROUTE_OUT="$route_out" ORDER_OUT="$order_out" SCUTIL_OUT="$scutil_out" \
    python3 - "$RESOLV_CONF" <<'PY'
import ipaddress, os, re, sys

resolv_conf = sys.argv[1]
route_out = os.environ.get("ROUTE_OUT", "")
order_out = os.environ.get("ORDER_OUT", "")
scutil_out = os.environ.get("SCUTIL_OUT", "")

def valid_ip(token):
    try:
        ipaddress.ip_address(token)
        return True
    except ValueError:
        return False

m_if = re.search(r"interface:\s*(\S+)", route_out)
primary_if = m_if.group(1) if m_if else ""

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
        if m_ns and valid_ip(m_ns.group(1)) and m_ns.group(1) not in existing:
            existing.append(m_ns.group(1))

if not existing:
    try:
        with open(resolv_conf, encoding="utf-8") as fh:
            for line in fh:
                m_ns = re.match(r"^\s*nameserver\s+(\S+)", line)
                if m_ns and valid_ip(m_ns.group(1)) and m_ns.group(1) not in existing:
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
  v="${v%$'\r'}"
  case "$k" in
    PRIMARY_IF) PRIMARY_IF="$v" ;;
    SERVICE) SERVICE="$v" ;;
    EXISTING_DNS) EXISTING_DNS="$v" ;;
  esac
done < <(read_network_state)

echo "Detected primary interface: '${PRIMARY_IF:-none}', service: '${SERVICE:-none}', existing DNS: '${EXISTING_DNS:-none}'"
ORIG_CONFIGURED_DNS=()
if [ -n "$SERVICE" ]; then
  echo "networksetup -getdnsservers '$SERVICE':"
  if ! orig_dns_out="$(networksetup -getdnsservers "$SERVICE" 2>&1)"; then
    printf '%s\n' "$orig_dns_out"
    echo "##[warning]networksetup -getdnsservers '$SERVICE' failed; leaving DNS unchanged."
    exit 0
  fi
  printf '%s\n' "$orig_dns_out"
  if [[ "$orig_dns_out" != *"There aren't any DNS Servers set"* ]]; then
    if ! parsed_orig="$(ORIG_DNS_OUT="$orig_dns_out" python3 - <<'PY'
import ipaddress, os, sys
lines = [ln.strip() for ln in os.environ.get("ORIG_DNS_OUT", "").splitlines() if ln.strip()]
if not lines:
    sys.exit(1)
for ln in lines:
    ipaddress.ip_address(ln)
for ln in lines:
    print(ln)
PY
)"; then
      echo "##[warning]Unrecognized output from networksetup -getdnsservers '$SERVICE'; leaving DNS unchanged."
      exit 0
    fi
    while IFS= read -r line; do
      line="${line%$'\r'}"
      [ -n "$line" ] && ORIG_CONFIGURED_DNS+=("$line")
    done <<< "$parsed_orig"
  fi
fi

probe_resolver() {
  local label="$1"
  local server_arg="$2"
  local proto_arg="$3"
  local host="$4"
  local out status qtime answers
  local -a dig_args=(+time=3 +tries=1 +noall +comments +answer +stats)
  if [ -n "$proto_arg" ]; then
    dig_args=("$proto_arg" "${dig_args[@]}")
  fi
  if [ -n "$server_arg" ]; then
    dig_args+=("@$server_arg")
  fi
  dig_args+=("$host" A)
  out="$(dig "${dig_args[@]}" 2>&1 || true)"
  status="$(printf '%s\n' "$out" | sed -n 's/.*status: \([A-Z]*\).*/\1/p' | head -n1)"
  qtime="$(printf '%s\n' "$out" | sed -n 's/.*Query time: //p' | head -n1)"
  answers="$(printf '%s\n' "$out" | awk '$4 == "A" {print $5}' | paste -sd',' -)"
  if [ -z "$status" ]; then
    status="$(printf '%s\n' "$out" | grep -m1 '^;;' || echo 'no-response')"
  fi
  printf '  %-8s %-4s %-35s status=%-12s time=%-10s ips=%s\n' \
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

# Build final server list: reachable public resolvers first, then any
# explicitly configured static servers, then discovered DHCP resolvers
# (deduplicated).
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
if [ "${#ORIG_CONFIGURED_DNS[@]}" -gt 0 ]; then
  for dns in "${ORIG_CONFIGURED_DNS[@]}"; do
    add_unique "$dns"
  done
fi
if [ -n "$EXISTING_DNS" ]; then
  read -r -a EXISTING_DNS_ARR <<< "$EXISTING_DNS"
  for dns in "${EXISTING_DNS_ARR[@]}"; do
    add_unique "$dns"
  done
fi

restore_dns() {
  if [ "${#ORIG_CONFIGURED_DNS[@]}" -gt 0 ]; then
    echo "##[warning]Post-change DNS verification failed or was interrupted; restoring original DNS servers on '$SERVICE': ${ORIG_CONFIGURED_DNS[*]}"
    if ! sudo -n networksetup -setdnsservers "$SERVICE" "${ORIG_CONFIGURED_DNS[@]}"; then
      echo "##vso[task.logissue type=error]Failed to restore original DNS servers on '$SERVICE'; runner left with unverified DNS configuration (${TARGET_DNS[*]})."
      return 1
    fi
  else
    echo "##[warning]Post-change DNS verification failed or was interrupted; rolling back '$SERVICE' to DHCP DNS."
    if ! sudo -n networksetup -setdnsservers "$SERVICE" Empty; then
      echo "##vso[task.logissue type=error]Failed to roll back '$SERVICE' to DHCP DNS; runner left with unverified DNS configuration (${TARGET_DNS[*]})."
      return 1
    fi
  fi
  dscacheutil -flushcache 2>/dev/null || true
  sudo -n killall -HUP mDNSResponder 2>/dev/null || true
  return 0
}

cleanup_dns() {
  local status=$?
  trap - EXIT
  trap '' TERM INT HUP
  # A failed diagnostic must not interrupt restoration during shell teardown.
  set +e
  if [ "$dns_pending" -eq 1 ]; then
    if ! restore_dns; then
      status=1
    fi
  fi
  exit "$status"
}

echo "Applying DNS servers on '$SERVICE': ${TARGET_DNS[*]}"
# Arm before the command so cancellation while it runs also restores the snapshot.
dns_pending=1
trap cleanup_dns EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
trap 'exit 129' HUP
if ! sudo -n networksetup -setdnsservers "$SERVICE" "${TARGET_DNS[@]}"; then
  dns_pending=0
  echo "##[warning]sudo networksetup -setdnsservers failed; leaving DNS unchanged."
  exit 0
fi

dscacheutil -flushcache 2>/dev/null || true
sudo -n killall -HUP mDNSResponder 2>/dev/null || true
if [ "$SETTLE_SECONDS" != "0" ]; then
  sleep "$SETTLE_SECONDS"
fi

echo "##[group]macOS DNS environment (after)"
echo "--- networksetup -getdnsservers '$SERVICE' ---"
networksetup -getdnsservers "$SERVICE" 2>&1 || true
echo "--- $RESOLV_CONF ---"
cat "$RESOLV_CONF" 2>/dev/null || true
echo "--- scutil --dns ---"
scutil --dns 2>/dev/null || true
echo "##[endgroup]"

# Verify OS getaddrinfo resolution + HTTPS reachability; roll back if broken.
echo "Verifying OS resolver and HTTPS connectivity after DNS change..."
read -r -d '' VERIFY_PY <<'PY' || true
import socket, sys, time
failed = []
for host in sys.argv[1:]:
    t0 = time.monotonic()
    try:
        infos = socket.getaddrinfo(host, 443, type=socket.SOCK_STREAM)
        ips = sorted({i[4][0] for i in infos})
        ms = (time.monotonic() - t0) * 1000.0
        print(f"  getaddrinfo OK   {host:35s} {ms:6.1f}ms -> {', '.join(ips[:4])}", flush=True)
    except Exception as exc:
        ms = (time.monotonic() - t0) * 1000.0
        print(f"  getaddrinfo FAIL {host:35s} {ms:6.1f}ms -> {exc}", flush=True)
        failed.append(host)
sys.exit(1 if failed else 0)
PY

verify_ok=1
if ! run_bounded "$VERIFY_TIMEOUT_SECONDS" python3 -c "$VERIFY_PY" "${PROBE_HOSTS[@]}"; then
  verify_ok=0
fi

if [ "$verify_ok" -eq 1 ]; then
  for url in \
    "https://static.rust-lang.org/dist/channel-rust-stable.toml.sha256" \
    "https://index.crates.io/config.json"; do
    if curl -fsSI --max-time 10 -o /dev/null -w "  curl OK   $url http=%{http_code} dns=%{time_namelookup}s total=%{time_total}s\n" "$url"; then
      :
    else
      echo "  curl FAIL $url"
      verify_ok=0
    fi
  done
fi

if [ "$verify_ok" -ne 1 ]; then
  exit 0
fi

trap - EXIT TERM INT HUP
echo "macOS fallback DNS active and verified on '$SERVICE': ${TARGET_DNS[*]}"
