---
name: plan-then-rubber-duck
description: Before implementing a non-trivial feature or protocol slice, write a concrete
  vertical-slice plan and rubber-duck it with the rubber-duck sub-agent to catch TDS/SMP wire bugs,
  deadlocks/cancellation races, FFI ownership mistakes, and scope errors before writing code. Use
  for new TDS/SMP messages or tokens, async state-machine changes, MARS/multiplexing, or FFI/binding
  boundary changes across mssql-tds and its sibling crates.
---

# Plan Then Rubber-Duck

The cheapest place to catch a design flaw is in the plan, not in committed code. In a TDS/SMP
driver, a bad framing assumption, cancellation race, or FFI lifetime bug often surfaces as a live
SQL Server hang or memory bug rather than a compile error. Before implementing non-trivial work,
write a concrete plan and let the `rubber-duck` sub-agent attack it.

## When to use

- A new **protocol slice** in `mssql-tds` — a TDS message, token parser, data-type encoding,
  encryption/auth handshake change, or `MC-SMP` / MARS framing and session multiplexing.
- Changes to **async state machines**, cancellation (`CancelHandle`), packet synchronization,
  connection recovery, or pooling boundaries.
- Changes spanning **`mssql-tds` and FFI/bindings** (`mssql-odbc`, `mssql-py-core`, `mssql-js`,
  `mssql-sqlcmd`, `mssql-rs`), especially handle locking, lifetime, or error-mapping contracts.
- Any design resting on a "fairly sure this is how the wire or reference driver behaves" assumption.

## When NOT to use

- Mechanical single-file edits, renames, doc edits, test-only additions, or bug fixes whose design
  is already settled.

## Steps

1. **Gather evidence first.**
   - Look up the relevant `[MS-TDS]` / `[MC-SMP]` section (via `docs/protocols/.local/section-index.md`,
     `MS-TDS.md`, and `MC-SMP.md` if present locally, or the official links in
     [`docs/protocols/README.md`](../../../docs/protocols/README.md)).
   - Check [`docs/protocols/spec-ambiguities.md`](../../../docs/protocols/spec-ambiguities.md) for
     known spec-vs-server traps in that section.
   - Check reference-driver behavior where parity applies (`msodbcsql` for `mssql-odbc`,
     `Microsoft.Data.SqlClient` / `mssql-jdbc` for TDS semantics) and existing crate instructions in
     `.github/instructions/`.
   - If live server behavior is uncertain, probe it against SQL Server (see `dev/dev-launchsql.sh`
     and `mssql-tds/tests/TRANSPORT_TESTS_README.md`) before finalizing the plan.

2. **Write the plan in the session `plan.md`** (or an untracked scratch note outside the repo when
   your host has no session `plan.md`; never commit scratch planning files to the repo).
   Include:
   - **Scope** — what is in and explicitly out of this pass.
   - **Vertical slices** — ordered, independently shippable increments (thin end-to-end slices
     rather than whole untested layers).
   - **Evidence test per slice** — the concrete observable that proves each slice works, named
     before coding, citing the `MS-TDS` / `MC-SMP` section or reference contract.
   - **Key design decisions** — structs, byte layouts, locking/cancellation invariants, async state
     size impact, and FFI ownership rules.
   - **Risks & simplifying claims** — assumptions the design relies on (endianness, packet
     boundaries, error recovery, lifetime/locking order).

3. **Rubber-duck the plan.** Invoke the `rubber-duck` sub-agent with the full design and explicit
   assumptions to challenge. Ask it to focus on correctness, wire framing, deadlocks/races, and ABI
   safety — not style. If no `rubber-duck` sub-agent is available in your host, run the same prompt
   through a fresh general-purpose or code-review agent session (different model when possible) or
   post the plan for a human design review, and record which reviewer was used.

4. **Triage findings.** For every blocking issue, fix the plan or record an explicit, reasoned
   trade-off. Re-run the design review if the redesign is substantial.

5. **Execute slice by slice.** Keep each slice green with `cargo bfmt` (or `.\scripts\bfmt.ps1`),
   `.\scripts\bclippy.ps1` / `./scripts/bclippy.sh` (or `cargo bclippy` when `mssql-tds` and
   `mssql-py-core` are untouched), and targeted `cargo nextest` / `cargo btest` runs.
   Cite specs with [`spec-cited-comments`](../spec-cited-comments/SKILL.md) and derive tests with
   [`protocol-to-tests`](../protocol-to-tests/SKILL.md).

## Rubber-duck prompt template

```text
Review this design for <feature> before implementation. Catch TDS/SMP wire bugs, deadlocks,
cancellation/timeout races, packet-sync hazards, FFI ownership/locking mistakes, and scope gaps.
Ignore style nits.

## Context
<crates, layering (Transport -> IO -> Token -> Message -> Client / FFI), and invariants>

## Spec / ground truth
<MS-TDS / MC-SMP section references, spec-ambiguities.md entries, and reference-driver or live-server evidence>

## Planned design
<vertical slices, structs, wire layouts, state transitions, locking/cancellation flow, error paths>

## Simplifying claims to scrutinize
1. <riskiest assumption, e.g. packet-boundary or cancellation invariant>
2. <second-riskiest assumption, e.g. FFI lifetime, borrow scope, or lock order>

Return prioritized blocking vs non-blocking issues, each with a concrete fix. If claim #N is
unsafe, explain why and propose the minimal safe version.
```

## Validate

- The session or scratch plan defines vertical slices with an explicit evidence test per slice.
- Every blocking design-review finding (from `rubber-duck` or its recorded fallback reviewer) is
  resolved in the plan or explicitly deferred with a guard.
- No temporary planning Markdown is committed to the repository.
