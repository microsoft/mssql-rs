---
name: audit-test-honesty
description: Catch cheating or vacuous tests — self-referential oracles, unanchored round-trips,
  vacuous asserts, swallowed failures, vacuously-satisfied loops, and single-point coverage — that
  pass without guarding behavior. Use when writing or reviewing tests across mssql-rs crates,
  during periodic test sweeps, or after a weak test lets a bug slip through.
---

# Audit Test Honesty

A green test you cannot trust is worse than no test: it advertises coverage that does not exist.
This skill catches vacuous and tautological tests **before** PR review, complementing the
post-hoc checks in [`code-review`](../code-review/SKILL.md).

In a TDS/SMP driver, the most common trap is an unanchored round-trip (`decode(encode(x)) == x`)
where both halves share the same wrong byte layout. Always anchor against an independent oracle:
literal spec bytes from `[MS-TDS]` / `[MC-SMP]` (`docs/protocols/.local/` or
[`docs/protocols/README.md`](../../../docs/protocols/README.md)), `mssql-mock-tds` wire capture,
live SQL Server, or a verified reference driver (`msodbcsql` / `Microsoft.Data.SqlClient`).

## When to use

- Before finishing tests for any value-producing code (wire serializers/parsers, type conversions,
  token readers, FFI marshalling, ODBC diagnostics).
- When reviewing a diff that adds or changes tests.
- As a targeted sweep after [`harvest-lesson`](../harvest-lesson/SKILL.md) finds a test gap.

## When NOT to use

Do not flag legitimate patterns: explicit negative-case rejection checks (`is_err()` paired with
error-variant/SQLSTATE assertions), clearly commented smoke tests, or intentional opt-in
integration tests guarded by env vars (such as `vector16` or `KERBEROS_TEST` in `mssql-tds/tests/`).

## The nine cheating-smell patterns

1. **Tautological / self-referential oracle.** Expected values are produced by calling the same
   function (or a copy of its logic) under test. *Fix:* assert against hand-computed literals, spec
   bytes, or an independent external oracle.
2. **Round-trip with no fixed-bytes anchor.** `decode(encode(x)) == x` lets symmetric bugs cancel.
   *Fix:* pair with a fixed-bytes test pinning exact wire bytes
   ([`protocol-to-tests`](../protocol-to-tests/SKILL.md)).
3. **Vacuous value oracle.** Only checking `is_ok()` / `is_some()` / `!is_empty()` /
   `matches!(_, Variant(_))` without inspecting the decoded value, SQLSTATE, or bytes. *Fix:*
   assert the exact value/error.
4. **Assertion-free smoke test.** Unwraps operations and asserts nothing without stating in a
   comment that it is strictly a no-panic smoke check.
5. **Vacuously satisfied loop or branch.** `assert!` inside a `for`/`while`/`if` that can run zero
   times (e.g., an empty result set or token stream). *Fix:* assert the expected count first
   (`assert_eq!(row_count, N)`).
6. **Swallowed failure.** `let _ = ...;`, `if let Err(_) = ... {}`, `.ok()`, or `unwrap_or_default()`
   hiding errors on the tested path. *Fix:* propagate with `?`/`unwrap()` and assert the outcome.
7. **Always-true predicate.** `assert!(true)`, `assert_eq!(x, x)`, `assert!(len >= 0)` on `usize`,
   or dead branches asserted as tautologies. *Fix:* replace with a falsifiable assertion.
8. **Fossilized disabled test.** Forgotten `#[ignore]` or commented-out assertions not tied to a
   documented opt-in test matrix (unlike documented `VECTOR16_TEST` / `KERBEROS_TEST` gates).
   *Fix:* re-enable with a real assertion or remove and track the gap in an issue.
9. **Honest-but-narrow (single-point) coverage.** Real oracle, but only one point of a multi-valued
   space is tested — e.g., only nullable columns (missing `NOT NULL`), only 2 packets (missing
   multi-packet overflow/flow control), only short values below `PacketWriter` flush threshold, or
   only `mssql-tds` without the binding path. *Fix:* enumerate load-bearing dimensions and run
   [`variant-hunting`](../variant-hunting/SKILL.md).

## Quick ripgrep sweep

Scope to changed test files or affected crate directories (never rely on grep alone for #1/#2 —
read the assertion's expected side):

```powershell
rg -n "#\[ignore\]|assert!\(true\)|\.len\(\) >= 0|>= 0usize" mssql-tds mssql-rs mssql-odbc mssql-py-core mssql-mock-tds mssql-sqlcmd
rg -n "assert!\([^;]*\.is_some\(\)\)|assert!\(![^;]*\.is_empty\(\)\)" mssql-tds mssql-rs mssql-odbc mssql-py-core
rg -n "let _ = |if let Err\(_\)|\.ok\(\);" mssql-tds\tests mssql-rs\tests mssql-odbc\tests
```

## Validate

- Every flagged test uses an independent oracle or has an explicit justification comment.
- Mutating the constant, condition, or byte layout under test makes the test fail under
  `cargo nextest`, then reverting restores green.
