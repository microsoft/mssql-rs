---
name: protocol-to-tests
description: Derive independent-oracle tests (fixed-bytes, round-trip, boundary, shape, scale, and
  cross-path) from an MS-TDS or MC-SMP specification section. Use when implementing or modifying a
  TDS/SMP message, packet framing rule, token parser, or data-type encoding in mssql-tds or
  mssql-mock-tds.
---

# Protocol to Tests

Every protocol element implemented from `[MS-TDS]` or `[MC-SMP]` should be backed by tests derived
directly from the specification and verified against an independent oracle. A round-trip alone can
be self-consistently wrong; a fixed-bytes test pins the actual wire layout.

For the end-to-end RED → GREEN → FALSIFY workflow, use
[`tdd-protocol-slice`](../tdd-protocol-slice/SKILL.md), which builds on these oracle rules.

## When to use

- Implementing or modifying a TDS/SMP message, header, token, feature extension, or data type in
  `mssql-tds` or `mssql-mock-tds`.
- Hardening protocol coverage after a bug or spec-ambiguity discovery.

## Steps

1. **Read the spec and ledger first.**
   - Locate the `[MS-TDS]` / `[MC-SMP]` section (via `docs/protocols/.local/section-index.md`,
     `MS-TDS.md`, and `MC-SMP.md` when present locally, or the official specs linked in
     [`docs/protocols/README.md`](../../../docs/protocols/README.md)).
   - Check [`docs/protocols/spec-ambiguities.md`](../../../docs/protocols/spec-ambiguities.md) for
     verified server divergences in that section.

2. **Author tests against an independent oracle before (or paired with) implementation.**
   Place pure wire unit tests in inline `#[cfg(test)]` modules (`mssql-tds/src/...`) and mock or
   live-server integration tests under `tests/`. Cover every applicable dimension:
   - **Fixed-bytes / hand-authored wire oracle:** assert the encoder emits literal spec bytes (or
     the decoder parses hand-authored / captured bytes into exact expected values). Never build the
     expected value by running the code under test.
   - **Round-trip (paired, never standalone):** `decode(encode(x)) == x`, paired with at least one
     fixed-bytes test so symmetric bugs cannot cancel out.
   - **Boundary & negative inputs:** truncated frames/tokens, invalid enum/type bytes, length or
     offset overflow, malformed headers — verifying clean `TdsResult::Err` with no panic.
   - **Shape / value-space:** test every load-bearing flag or variant (e.g., nullable vs `NOT NULL`,
     empty vs non-empty, NULL vs typed NULL, PLP vs fixed length), not only the single shape shown
     in a spec example.
   - **Scale:** for streaming, bulk copy, multi-packet framing, or SMP flow-control windows, test at
     realistic scale (many packets/frames, multi-KB/MB payloads, window rollover), not just 1–3
     trivial rows or 2 packets.
   - **All affected paths:** test every path that shares the mechanism (e.g., SQL batch, RPC, bulk
     copy, `mssql-mock-tds`, and affected bindings when crossing FFI).
   - **Cite the section** in the test name or comment per
     [`spec-cited-comments`](../spec-cited-comments/SKILL.md).

3. **Run with `cargo nextest` and falsify.**
   - Run targeted tests via `cargo nextest run -p mssql-tds --lib <filter>` (or integration targets
     under `tests/`). Never use bare `cargo test`.
   - Temporarily break the implementation (flip endianness, alter a flag/length, skip a check) and
     confirm the test fails, then revert (see [`audit-test-honesty`](../audit-test-honesty/SKILL.md)).

4. **Confirm against live SQL Server when the spec is ambiguous.**
   - Use `dev/dev-launchsql.sh` and `.env` (see `mssql-tds/tests/TRANSPORT_TESTS_README.md`) to
     capture real server behavior, turn captured bytes into a fixed-bytes unit test, and record any
     genuine ambiguity via [`spec-ambiguity-ledger`](../spec-ambiguity-ledger/SKILL.md).

## Validate

- New/changed wire logic has a fixed-bytes test in addition to any round-trip test.
- Negative/boundary, shape, and scale cases are covered where applicable.
- Test names or adjacent comments cite the `MS-TDS` / `MC-SMP` section.
- Falsification confirmed each new test fails when the behavior under test is broken.
- `cargo nextest`, `cargo bfmt`, and `cargo bclippy` pass.
