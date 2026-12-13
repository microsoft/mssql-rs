---
name: tdd-protocol-slice
description: Drive one protocol slice (a TDS/SMP message, framing behavior, token parser, or data
  type) test-first through a strict loop — failing independent-oracle test, minimal implementation,
  mandatory falsification, then spec-cited comments and ledger sync. Use when adding or modifying
  wire-protocol code in mssql-tds or mssql-mock-tds.
---

# TDD Protocol Slice

Turn a single `[MS-TDS]` or `[MC-SMP]` slice into verified, honest coverage using a repeatable
test-first loop. The test comes first against an independent oracle, and an explicit falsification
step proves the test catches regressions before the slice lands. Ties together
[`protocol-to-tests`](../protocol-to-tests/SKILL.md),
[`audit-test-honesty`](../audit-test-honesty/SKILL.md),
[`spec-cited-comments`](../spec-cited-comments/SKILL.md), and
[`spec-ambiguity-ledger`](../spec-ambiguity-ledger/SKILL.md).

## When to use

- Adding or changing a TDS/SMP message, packet header/framing rule, token parser, feature
  extension, or data type in `mssql-tds` or `mssql-mock-tds`.

## When NOT to use

- Pure doc edits, renames, or non-wire refactors with no protocol behavior change.

## The loop (one slice at a time)

```mermaid
graph LR
    RED["RED: failing test<br/>(independent oracle)"] --> GREEN["GREEN: minimal impl"]
    GREEN --> FAL["FALSIFY: break impl,<br/>test goes red, revert"]
    FAL --> SYNC["SYNC: comments, ledger,<br/>nextest + bfmt + bclippy"]
```

1. **RED — write the failing test first against an independent oracle.**
   - Look up the `[MS-TDS]` / `[MC-SMP]` section (via `docs/protocols/.local/section-index.md` and
     `MS-TDS.md` / `MC-SMP.md` when present locally, or the official links in
     [`docs/protocols/README.md`](../../../docs/protocols/README.md)), and check
     [`docs/protocols/spec-ambiguities.md`](../../../docs/protocols/spec-ambiguities.md).
   - Derive expected bytes/values independently of the code under test (hand-authored bytes, spec
     section 4 packet captures, or live SQL Server captures — see
     [`protocol-to-tests`](../protocol-to-tests/SKILL.md)).
   - Run with `cargo nextest run -p mssql-tds --lib <filter>` (or the relevant integration target).
     - New code: must fail to compile or fail an assertion.
     - Testing already-implemented code (no natural RED): step 3 (FALSIFY) is mandatory proof.

2. **GREEN — minimal implementation.**
   - Implement the smallest change respecting `mssql-tds` layering (`transport` → `io` → `token` →
     `message` → `connection`).
   - Run targeted `cargo nextest`, `cargo bfmt`, and `.\scripts\bclippy.ps1` / `./scripts/bclippy.sh`
     (or `cargo bclippy` plus `cargo clippy --frozen -p mssql-tds --lib -- -D warnings` when
     modifying `mssql-tds`; also run `.\scripts\bfmt.ps1` / `./scripts/bfmt.sh` if `mssql-py-core`
     is affected, and `cargo fmt` / `cargo clippy` separately inside `mssql-mock-tds-py/` if it is
     affected).

3. **FALSIFY — prove the oracle bites.**
   - Temporarily break the implementation in a way the slice must catch (flip endianness, alter a
     token/flag byte, drop a mask, off-by-one a length, skip a guard).
   - Re-run the slice test via `cargo nextest` — it **must fail**.
   - Revert the temporary break and confirm green. If the test stayed green while broken, the
     oracle is weak or tautological — fix it per
     [`audit-test-honesty`](../audit-test-honesty/SKILL.md).
   - Apply and revert breaks with an edit, or touch the file after restoring a copy: `Copy-Item`
     and `cp -p` keep the old mtime, cargo then treats the file as unchanged, and the next run
     silently tests the broken build. A scratch worktree sharing `CARGO_TARGET_DIR` does the same
     across worktrees, so give it a target directory of its own.

4. **SYNC — keep comments, ledger, and tracking current.**
   - Verify wire comments cite `MS-TDS` / `MC-SMP` section numbers
     ([`spec-cited-comments`](../spec-cited-comments/SKILL.md)).
   - If the slice exposed a spec ambiguity or server contradiction, add the entry to
     `docs/protocols/spec-ambiguities.md` in the same change
     ([`spec-ambiguity-ledger`](../spec-ambiguity-ledger/SKILL.md)).
   - Update session `todos` (or your host's task tracker) when tracking a multi-slice plan.

## Oracle quick-reference

- **Decode:** hand-author wire bytes in `#[cfg(test)]` and assert the exact decoded struct/value.
- **Encode:** assert emitted wire bytes equal a literal byte slice; pair any round-trip with a
  fixed-bytes test so symmetric bugs cannot cancel.
- **Spec section 4 examples:** verify the byte count matches the packet `Length` field before
  copying hex dumps from `MS-TDS.md`.

## Validate

- The slice test uses an independent oracle (does not compute expected values via code under test).
- FALSIFY turned the test red on a broken implementation and green again after revert.
- `cargo nextest`, `cargo bfmt`, and `.\scripts\bclippy.ps1` / `./scripts/bclippy.sh` (or
  `cargo bclippy` plus `cargo clippy --frozen -p mssql-tds --lib -- -D warnings` for `mssql-tds`)
  are clean.
