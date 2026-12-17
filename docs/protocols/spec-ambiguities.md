# Spec Ambiguities Ledger

Section-keyed log of places where `[MS-TDS]` or `[MC-SMP]` is unclear, underspecified, or
contradicts what SQL Server or a reference driver (`msodbcsql`, `Microsoft.Data.SqlClient`,
`mssql-jdbc`) actually does on the wire.

The spec prose is not the final authority — real SQL Server behavior is. When the spec leaves a wire
detail open or disagrees with SQL Server, verify the behavior empirically and record the resolution
here so future contributors do not re-derive it.

Complements the protocol references in [`README.md`](./README.md):

- Official `[MS-TDS]` / `[MC-SMP]` specifications (and optional local Markdown copies under
  gitignored `docs/protocols/.local/`).
- This file — verified spec-vs-server gotchas and resolutions.

**Workflow:** managed by [`spec-ambiguity-ledger`](../../.github/skills/spec-ambiguity-ledger/SKILL.md).
Consult this ledger by section number before implementing a protocol section. When you resolve a
genuine ambiguity, add an entry in the same commit as the fix and its test.

**What does not belong here:** wire layouts that are unusual but clearly specified in the spec.
Document those inline with [`spec-cited-comments`](../../.github/skills/spec-cited-comments/SKILL.md)
and pin them with a unit test rather than adding ledger noise.

## Index

| Doc | Section | Topic | One-line resolution |
| --- | --- | --- | --- |
| `MC-SMP` | `3.1.3.1` / `3.1.5.2.3` | Receive window wider than the initial four packets | SQL Server 2017–2025 honor a client `WNDW` of up to 1024 packets, and each client ACK costs the server sending time; `SmpSessionCore` supports configurable base windows up to 64 packets, grows ×4 up to 1024 from a shared pool at ≥ 32 MiB/s with half-window ACKs, and keeps 4 packets / ACK every 2 for fixed spec-default windows |

## MC-SMP 3.1.3.1 / 3.1.5.2.3 — Receive window wider than the initial four packets

**What the spec says / leaves open.** `[MC-SMP] 3.1.3.1` initializes `HighWaterForRecv` to 4, and
`3.1.5.2.2` advances it by one per packet the higher layer retrieves, so the receive window stays
at four packets. The `4.1` SYN example calls `WNDW = 4` "the default of 4 receive buffers posted",
`3.1.5.2.1` notes a maximum send window of 4 "for the implementation described in this document",
and `3.1.5.2.3` leaves the ACK algorithm to the implementation (Appendix A `<3>`: Microsoft ACKs
every other retrieved packet). The spec does not say whether a peer honors a larger window.

**What really happens.** With four packets of credit and an ACK every two, a session receives two to
four packets per round trip: a 4 MiB MARS result ran at 57 MiB/s against 747 MiB/s over plain TDS
on the same connection path. Advertising a larger initial `WNDW` (and therefore a larger
`HighWaterForRecv` thereafter) works on SQL Server 2017 (`14.x`), 2019, 2022 and 2025 (Linux
containers): the server streams up to the advertised credit with no error, up to a 1024-packet
`SYN` window, and accepts a `WNDW` that jumps by hundreds of packets in one ACK, on every one of
these versions.

Beyond about 64 packets, credit stops being the limit; **ACK frequency** is. With 64 packets of
credit and an ACK every 16, the server still holds 31–60 credits after each burst of DATA, but its
bursts start about 150 µs after each client ACK, and each ACK costs it about 140 µs of sending time.
On 16 MiB `GENERATE_SERIES` reads (SQL Server 2025, median of 3 rotated repetitions, MiB/s with
TLS off / on; plain TDS ~700 / 485):
- `64 / 16` (base): `373 / 252`; `64 / 48` (too little headroom): `264 / 218`.
- `256 / 64`: `553 / 342`; **`256 / 128` (intermediate grown step)**: `488 / 373` (TLS on beats
  `256 / 64` with reps `368.4 / 372.6 / 414.0` MiB/s; TLS off showed wide run-to-run spread across
  the three reps, `480.1 / 487.5 / 608.1` MiB/s, with the top rep exceeding `256 / 64`'s median).
- `512 / 128`: `645 / 401`; `512 / 256`: `667 / 382`.
- `1024 / 16`: `454 / 257`; `1024 / 256`: `604 / 389`; **`1024 / 512` (max grown step)**:
  `634 / 410` (beats `1024 / 256` on both TLS off and on and sits near `1024 / 768` at `644 / 424`
  while retaining 512 packets of credit headroom).

On 32 MiB reads (SQL Server 2025, median of 3 rotated repetitions, TLS off / on), the full adaptive
policy (`auto`: `64/16 -> 256/128 -> 1024/512`) ran at `717 / 477` MiB/s vs fixed `1024/512` at
`714 / 444`, non-growing `64/16` (`nogrow`) at `500 / 245`, and plain TDS at `783 / 465`. In the
paired server-CPU sweep on the same workload, `auto` cut SQL Server CPU per MiB by ~47% vs `nogrow`
(`1.67 / 2.71` vs `3.13 / 5.08` ms/MiB), matching fixed `1024/512` (`1.66 / 2.71` ms/MiB; plain
TDS `1.50 / 2.16` ms/MiB).

At the base `64/16` window, measured workload rates separate by an order of magnitude: CPU-paced
queries ran at `14.2–16.3` MiB/s (~`15` MiB/s), cross-join sources at `175–220` MiB/s, and fast
`GENERATE_SERIES` streaming at `230–376 / 189–261` MiB/s (TLS off / on). Analytically, per-ACK
server cost is roughly `rate / (T · P) × 140 µs`: at `T = 16`, `P = 8000` bytes, `32` MiB/s
corresponds to ~`3.7%` ACK overhead (vs ~`34%` at `300` MiB/s) while still letting credit-limited
links up to ~`15–16` ms RTT (`512 KiB / 32 MiB/s`) grow. The `32 MiB/s` trigger was chosen from these
measured workload endpoints and the ACK-cost derivation rather than from a sweep over intermediate
trigger values.

**Resolution (what we do).** `SmpSessionCore` accepts a `SmpRecvWindow { base, max }` clamped to
`4..=64` base and `base..=1024` max (`INITIAL_SMP_WINDOW`, `MAX_SMP_RECV_WINDOW`,
`MAX_GROWN_SMP_RECV_WINDOW`). At the spec default (`base = max = 4`), it ACKs every 2 packets and
never grows. For wider windows, it ACKs every quarter window (`max(2, base / 4)`), and when a
reader retrieves a full window of the current response at 32 MiB/s or faster, it grows the window
×4 up to `max`, advertises the growth immediately, and ACKs every half window thereafter
(`max(base_threshold, window / 2)`). Growth beyond `base` is borrowed from a shared
`SmpRecvGrowthPool` so sessions sharing a pool cannot exceed its bounded credit, and is returned
once the session is past `FIN` with nothing left queued (or dropped). At most one `ACK` per session
is queued at a time and stamped with the latest `high_water_for_recv` via `stamp_ack_if_needed` (or
elided when an intervening `DATA` already piggybacked it).

**Authoritative source.** Empirical measurement against `mcr.microsoft.com/mssql/server`
`2017-latest`, `2019-latest`, `2022-latest`, and `2025-latest`.

**Pinned by.** `mssql-tds/src/connection/transport/smp/session.rs` +
`wide_window_admits_full_credit_and_acks_every_quarter`,
`retrieving_everything_sent_always_leaves_peer_credit`,
`one_queued_ack_per_session_carries_the_latest_window`,
`fast_reader_grows_its_window_and_acks_less_often`, `growth_needs_32_mib_per_second_of_payload`,
`growth_is_advertised_at_once_even_off_the_ack_schedule`,
`growth_pool_is_conserved_across_sessions`,
`state_machine_invariants_hold_under_interleaved_traffic_and_wraparound`.

## Entry template

```markdown
## MS-TDS X.Y.Z — <topic>

**What the spec says / leaves open.** <what the prose states and fails to pin down>

**What really happens.** <observed SQL Server and/or reference-driver behavior>

**Resolution (what we do).** <concrete rule implemented in mssql-rs>

**Authoritative source.** <live SQL Server test/capture and/or reference-driver file:line>

**Pinned by.** `<crate/src/...>` + `<test name(s)>`
```

Keep entries sorted by document (`MS-TDS`, then `MC-SMP`) and then numerically by section number.
Mirror each entry's one-line resolution into the index table above.
