// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What a pair of each workload must stay within, and the exact arithmetic the
//! gate decides with. `perf-lab/mars-gate-policy.md` explains the classes.

use std::{cmp::Ordering, collections::BTreeMap};

use serde_json::{Value, json};

use super::Result;
use super::allowances::{Allowances, Class, Host};

/// One pair's results, keyed by workload ID (see `pair`).
pub(super) type Pair = BTreeMap<String, Value>;

/// An exact decimal, `units` × 10^−`scale`. The gate decides on these, as the
/// ODBC comparator decides on Python's `Decimal(str(x))`: an `f64` reads as the
/// shortest decimal that round-trips, so a pair exactly at its limit passes.
#[derive(Clone, Copy, Debug)]
pub(super) struct Dec {
    units: i128,
    scale: u32,
}

impl Dec {
    pub(super) const fn int(units: i128) -> Self {
        Self { units, scale: 0 }
    }

    pub(super) fn parse(text: &str) -> Result<Self> {
        let digits = text.strip_prefix('-').unwrap_or(text);
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let decimal = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if whole.is_empty() || !decimal(whole) || !decimal(fraction) {
            return Err(format!("not a decimal number: {text}").into());
        }
        let mut units = 0i128;
        for digit in whole.bytes().chain(fraction.bytes()) {
            units = units
                .checked_mul(10)
                .and_then(|u| u.checked_add(i128::from(digit - b'0')))
                .ok_or_else(|| format!("decimal out of range: {text}"))?;
        }
        Ok(Self {
            units: if digits.len() < text.len() {
                -units
            } else {
                units
            },
            scale: u32::try_from(fraction.len())?,
        })
    }

    pub(super) fn of(value: f64) -> Result<Self> {
        if !value.is_finite() {
            return Err(format!("not a finite number: {value}").into());
        }
        Self::parse(&value.to_string())
    }

    fn of_json(value: &Value) -> Option<Self> {
        Self::of(value.as_f64()?).ok()
    }

    fn aligned(self, other: Self) -> Result<(i128, i128, u32)> {
        let scale = self.scale.max(other.scale);
        let lift = |d: Self| {
            10i128
                .checked_pow(scale - d.scale)
                .and_then(|factor| d.units.checked_mul(factor))
                .ok_or("decimal overflow")
        };
        Ok((lift(self)?, lift(other)?, scale))
    }

    pub(super) fn add(self, other: Self) -> Result<Self> {
        let (a, b, scale) = self.aligned(other)?;
        let units = a.checked_add(b).ok_or("decimal overflow")?;
        Ok(Self { units, scale })
    }

    pub(super) fn sub(self, other: Self) -> Result<Self> {
        self.add(Self {
            units: -other.units,
            scale: other.scale,
        })
    }

    pub(super) fn mul(self, other: Self) -> Result<Self> {
        let units = self
            .units
            .checked_mul(other.units)
            .ok_or("decimal overflow")?;
        Ok(Self {
            units,
            scale: self.scale + other.scale,
        })
    }

    pub(super) fn cmp(self, other: Self) -> Result<Ordering> {
        let (a, b, _) = self.aligned(other)?;
        Ok(a.cmp(&b))
    }

    pub(super) fn exceeds(self, limit: Self) -> Result<bool> {
        Ok(self.cmp(limit)? == Ordering::Greater)
    }

    /// For reports only; decisions stay exact.
    pub(super) fn to_f64(self) -> f64 {
        self.units as f64 / 10f64.powi(self.scale as i32)
    }
}

/// 1%, so that 100 + `allowed_percent` percent is exact.
const PERCENT: Dec = Dec { units: 1, scale: 2 };
/// The allocation ratchet admits 3% more than the recorded delta, or one
/// allocation or KiB when that is more.
const RATCHET_TOLERANCE: Dec = Dec { units: 3, scale: 2 };

/// SQL Server grants a MARS session 4 packets of send credit and acknowledges
/// every 2 packets it retrieves (`MC-SMP 3.1.3.1`; see
/// `docs/protocols/spec-ambiguities.md`, MC-SMP 3.1.3.1 / 3.1.5.2.3), so a
/// request of P packets waits for ⌈(P − 4) / 2⌉ acknowledgements. Returns P and
/// those waits for a request of `request_bytes` after its `ALL_HEADERS`: a SQL
/// batch's UTF-16 text (`MS-TDS 2.2.6.7`), or an RPC's procedure, options and
/// parameters (`MS-TDS 2.2.6.6`).
pub(super) fn send_window_waits(packet_size: u64, request_bytes: u64) -> (u64, u64) {
    // MS-TDS 2.2.5.3 / 2.2.5.3.2: the request's ALL_HEADERS is its TotalLength
    // and one transaction descriptor header (length, type, descriptor, request
    // count).
    const ALL_HEADERS: u64 = 4 + 4 + 2 + 8 + 4;
    // MS-TDS 2.2.3.1: every packet starts with an 8-byte header.
    const PACKET_HEADER: u64 = 8;
    let packets = (ALL_HEADERS + request_bytes).div_ceil(packet_size - PACKET_HEADER);
    (packets, packets.saturating_sub(4).div_ceil(2))
}

/// The allowance a workload has on this host.
#[derive(Debug)]
pub(super) struct Rule {
    /// What the report shows of it.
    pub(super) allowance: Value,
    pub(super) kind: Kind,
}

#[derive(Debug)]
pub(super) enum Kind {
    /// A pair fails when MARS ON takes more than `ratio` × MARS OFF, where
    /// `ratio` is 1 + `allowed_percent` / 100, derived from a `basis` share.
    ServerCpu {
        ratio: Dec,
        counter: &'static str,
        basis: f64,
    },
    /// MARS ON may take MARS OFF × the threshold plus the send window's
    /// predicted waits, each priced at the probe's round trip, and the ON−OFF
    /// allocations and bytes may not exceed the recorded ones beyond tolerance.
    SendWindow {
        probe: String,
        ceiling_ns: Dec,
        allocations: Dec,
        kib: Dec,
    },
}

/// The rules of the workloads whose allowances apply on `host`.
pub(super) fn rules(allowances: &Allowances, host: &str) -> Result<BTreeMap<String, Rule>> {
    let mut rules = BTreeMap::new();
    for (id, entry) in &allowances.entries {
        let Some(on_host) = entry.hosts.get(host) else {
            continue;
        };
        let rule = match (&entry.class, on_host) {
            (
                Class::ServerCpu { counter },
                Host::ServerCpu {
                    share_percent,
                    allowed_percent,
                    provisional,
                },
            ) => Rule {
                allowance: json!({
                    "class": "server_cpu", "policy_section": entry.policy_section, "host": host,
                    "share_counter": counter, "sql_server_share_percent": share_percent,
                    "allowed_percent": allowed_percent, "provisional": provisional,
                }),
                kind: Kind::ServerCpu {
                    ratio: Dec::int(100 + i128::from(*allowed_percent)).mul(PERCENT)?,
                    counter,
                    basis: *share_percent,
                },
            },
            (
                Class::ProtocolWait { probe },
                Host::ProtocolWait {
                    allocations,
                    kib,
                    ceiling_ns,
                    provisional,
                },
            ) => Rule {
                allowance: json!({
                    "class": "protocol_wait", "policy_section": entry.policy_section, "host": host,
                    "round_trip_probe": probe, "round_trip_probe_ceiling_ns": ceiling_ns,
                    "allocations_delta_per_iteration": allocations,
                    "kib_delta_per_iteration": kib, "provisional": provisional,
                }),
                kind: Kind::SendWindow {
                    probe: probe.clone(),
                    ceiling_ns: Dec::of(*ceiling_ns)?,
                    allocations: Dec::of(*allocations)?,
                    kib: Dec::of(*kib)?,
                },
            },
            _ => unreachable!("allowances::host parses each host by its entry's class"),
        };
        rules.insert(id.clone(), rule);
    }
    Ok(rules)
}

/// Whether a workload's pair exceeded its limit, and what the report shows of it.
#[derive(Debug)]
pub(super) struct Judgement {
    pub(super) exceeded: bool,
    pub(super) check: Value,
}

/// Judges workload `id` in one pair; without a rule, against the threshold.
pub(super) fn judge(
    id: &str,
    rule: Option<&Rule>,
    threshold: Dec,
    pair: &Pair,
) -> Result<Judgement> {
    let result = pair
        .get(id)
        .ok_or_else(|| format!("{id}: not measured in this pair"))?;
    let time = |result: &Value, mode: &str| {
        Dec::of_json(&result[format!("mars_{mode}_ns")])
            .ok_or_else(|| format!("{id}: missing MARS {mode} time"))
    };
    let (off, on) = (time(result, "off")?, time(result, "on")?);
    let needs = |what: &str| format!("{id}: its MARS gate allowance needs {what} in every pair");
    let (limit, reasons, mut check) = match rule.map(|rule| &rule.kind) {
        None => (off.mul(threshold)?, Vec::new(), json!({})),
        Some(Kind::ServerCpu { ratio, counter, .. }) => {
            if !result["sql_server_share_percent"][counter].is_number() {
                return Err(needs(&format!("SQL Server's {counter}")).into());
            }
            (off.mul(*ratio)?, Vec::new(), json!({}))
        }
        Some(Kind::SendWindow {
            probe,
            ceiling_ns,
            allocations,
            kib,
        }) => {
            let facts = &result["send_window"];
            let (Some(packet_size), Some(request_bytes)) = (
                facts["packet_size"].as_u64(),
                facts["request_bytes"].as_u64(),
            ) else {
                return Err(needs("the send-window model's facts").into());
            };
            let probe_result = pair
                .get(probe)
                .ok_or_else(|| needs(&format!("its round-trip probe {probe}")))?;
            // The probe's own gate admits its MARS ON time up to OFF × the
            // threshold, and the ceiling bounds a slowdown of both modes, so a
            // slower probe raises the price of a wait only up to those bounds.
            let mut round_trip = (time(probe_result, "on")?, "probe MARS ON");
            for candidate in [
                (
                    time(probe_result, "off")?.mul(threshold)?,
                    "probe MARS OFF × threshold",
                ),
                (*ceiling_ns, "ceiling"),
            ] {
                if candidate.0.cmp(round_trip.0)? == Ordering::Less {
                    round_trip = candidate;
                }
            }
            let (packets, waits) = send_window_waits(packet_size, request_bytes);
            let budget = off
                .mul(threshold)?
                .add(Dec::int(i128::from(waits)).mul(round_trip.0)?)?;
            let delta = |key: &str| -> Result<Dec> {
                let count = |mode: &str| {
                    Dec::of_json(&result[format!("mars_{mode}_allocations")][key])
                        .ok_or_else(|| needs("allocation counts"))
                };
                count("on")?.sub(count("off")?)
            };
            let (allocations_delta, bytes_delta) = (
                delta("allocations_per_iteration")?,
                delta("bytes_per_iteration")?,
            );
            let ratchet = |recorded: Dec| -> Result<Dec> {
                let tolerance = Dec {
                    units: recorded.units.abs(),
                    scale: recorded.scale,
                }
                .mul(RATCHET_TOLERANCE)?;
                let one = Dec::int(1);
                recorded.add(if one.exceeds(tolerance)? {
                    one
                } else {
                    tolerance
                })
            };
            let mut reasons = Vec::new();
            if allocations_delta.exceeds(ratchet(*allocations)?)? {
                reasons.push("allocations");
            }
            if bytes_delta.exceeds(ratchet(*kib)?.mul(Dec::int(1024))?)? {
                reasons.push("bytes");
            }
            let check = json!({
                "send_window": {
                    "packet_size": packet_size, "request_bytes": request_bytes,
                    "packets": packets, "waits": waits,
                    "round_trip_ns": round_trip.0.to_f64(), "round_trip_bound": round_trip.1,
                },
                "allocations_delta_per_iteration": allocations_delta.to_f64(),
                "kib_delta_per_iteration": bytes_delta.to_f64() / 1024.0,
            });
            (budget, reasons, check)
        }
    };
    let mut reasons = reasons;
    if on.exceeds(limit)? {
        reasons.insert(0, "time");
    }
    check["limit"] = json!(limit.to_f64() / off.to_f64());
    check["exceeded"] = json!(!reasons.is_empty());
    if !reasons.is_empty() {
        check["reasons"] = json!(reasons);
    }
    if let Some(rule) = rule {
        check["allowance"] = rule.allowance.clone();
    }
    Ok(Judgement {
        exceeded: !reasons.is_empty(),
        check,
    })
}

#[cfg(test)]
#[path = "limits/tests.rs"]
mod tests;
