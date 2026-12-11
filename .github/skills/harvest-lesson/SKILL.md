---
name: harvest-lesson
description: After fixing a hard or surprising bug, distill the root cause and the false-confidence
  signal that hid it into durable artifacts — a guidance or gate update naming the pattern, the
  audit question and the required test shape, backed by a falsified regression test, a variant
  sweep, a spec-ambiguity ledger entry or a spec-cited comment — in the same change so the bug
  class cannot silently recur.
---

# Harvest Lesson

A bug that took multiple hypotheses or bypassed existing tests exposes a blind spot in tests,
mental models, or documentation. Fixing only the symptom leaves the rest of the class open. Turn
the debugging cost into durable protection in the same change.

## When to use

Right after fixing a bug that:
- surprised you or required multiple wrong hypotheses,
- slipped past existing green tests (false confidence),
- occurred at a recurring seam (TDS/SMP framing, endianness, TLS/auth handshake, token streaming,
  cancellation/timeout cleanup, FFI lifetime/locking, ODBC parity), or
- was only exposed by live SQL Server or a reference driver (`msodbcsql`, `Microsoft.Data.SqlClient`).

## When NOT to use

Routine typos or one-off mistakes whose obvious regression test generalizes to nothing.

## Steps

1. **Name the root cause and why it hid (one sentence each).**
   - *Root cause:* the concrete mechanism (e.g. packet header length written little-endian instead
     of big-endian per `MS-TDS 2.2.3.1.3`).
   - *Why it hid:* the false-confidence signal — a tautological/unanchored test, an untested
     threshold/path, or an unchallenged assumption (classify with
     [`audit-test-honesty`](../audit-test-honesty/SKILL.md)).

2. **Generalize to the class and hunt variants.**
   - State the rule the bug is an instance of and scan nearby call sites for the same pattern.
   - Run [`variant-hunting`](../variant-hunting/SKILL.md) across sibling features and other points
     of the same shape/scale/path space.

3. **Kill the false-confidence signal.**
   - Replace or harden any weak test that passed while the bug existed so it asserts against an
     independent oracle and passes the
     [`audit-test-honesty`](../audit-test-honesty/SKILL.md#falsification-protocol) falsification
     protocol against the pre-fix code or mutant.

4. **Persist to the right durable home(s) in the same change:**
   - **Regression test (always, as evidence):** pin the fixed behavior in inline `#[cfg(test)]`,
     `mssql-mock-tds`, or `tests/`, verified with `cargo nextest` and falsification. It proves this
     fix; it does not stop the next instance of the class.
   - **Guidance or gate update (the default whenever the class can recur):** name the generic
     pattern (no function, test or PR names), the audit question that exposes it, and the required
     test shape, in its home: a skill, a `.github/instructions/` file, an agent or prompt, or an
     automated gate such as a CI step or script check. Keep it concise — no post-mortems in repo
     docs. [`address-review-feedback`](../address-review-feedback/SKILL.md) step 5 maps each escape
     class to its home.
   - **Spec ambiguity ledger:** if the spec was unclear or contradicted SQL Server, record the
     resolution in `docs/protocols/spec-ambiguities.md` via
     [`spec-ambiguity-ledger`](../spec-ambiguity-ledger/SKILL.md).
   - **Spec-cited comment:** add a concise *why* + section/reference citation at the fix site via
     [`spec-cited-comments`](../spec-cited-comments/SKILL.md).

## Validate

- A new/hardened independent-oracle test guards the bug class and fails against the pre-fix code.
- Any weak test that gave false confidence was fixed or replaced.
- When the class can recur, a guidance or gate update names its pattern, audit question, required
  test shape and home.
- Durable artifacts (test, guidance or gate update, ledger entry, comment) land in the same change
  as the fix.
