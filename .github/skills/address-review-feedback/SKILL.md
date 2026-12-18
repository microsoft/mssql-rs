---
name: address-review-feedback
description: >-
  Address PR review feedback (Copilot or human) in microsoft/mssql-rs through a fixed
  protocol: triage, root-cause why the issue was missed, hunt variants, fix, prevent recurrence,
  and reply or record dispositions with brief executive bullets. Use whenever acting on review
  threads or on a Copilot "Needs a closer look" review summary, including across a stacked PR
  series.
---

# Address Review Feedback

A review finding is evidence that a bug class escaped every earlier check. Fixing only the flagged
line leaves both the class and the blind spot open. Process every inline thread — and every
Copilot **"Needs a closer look"** review summary — through the same six steps, and answer with the
evidence.

## When to use

- Acting on review threads on any mssql-rs PR, from Copilot or a human.
- Acting on any Copilot review summary with a **"Needs a closer look"** verdict — whether or not
  open inline threads are listed, because Copilot carries over unresolved threads from earlier
  rounds while sometimes naming a distinct unthreaded concern in the verdict rationale.
- Batches of review findings across stacked PRs: handle them in one bottom-up round.

## When NOT to use

- Reviewing someone else's PR: use [`code-review`](../code-review/SKILL.md).
- A question that needs an answer, not a change: reply directly.

## Steps

### 1. Triage

Inspect inline `reviewThreads`, and check every Copilot review summary for a **"Needs a closer
look"** verdict — even when open inline threads are listed, because Copilot's open-issues list
carries over unresolved threads from earlier rounds while the verdict rationale can name a
different, unthreaded concern.

Record one row per inline thread — and, for every **"Needs a closer look"** verdict, one row for
each distinct concern in its verdict rationale — before touching code (session SQL table
`review_triage`, or a scratch table in your notes if the host has no session SQL tool: thread or
review id, PR, file:line or scope, class, severity, owner, decision). If a verdict rationale
concern restates an open inline thread, mark it `dedupe` and link that thread; otherwise triage it
as an unthreaded finding.

- **Verify the claim** with a failing test, a mock probe, or a code trace. Reviewers, Copilot
  included, are sometimes wrong, so never fix a claim you haven't reproduced.
  - **Empirical bar for unthreaded "Needs a closer look" concerns:** do not dismiss an unthreaded
    concern as an environment or scope limitation without genuine empirical effort. Before
    choosing `track` or `decline`, check what can be verified directly — locally installed
    reference drivers (such as `.NET` / `Microsoft.Data.SqlClient`), live SQL Server, cross-crate
    decoding tests, or real wire/multi-packet fixtures — and run an empirical probe that exercises
    the concern to either prove the behavior or uncover and fix a real defect. Record the probe
    (command or fixture, and result) and, for each verification route you could not use, the
    failed invocation or confirmed absence.
- **Decision:**
  - `fix` (follow steps 2–5 for both inline threads and verified unthreaded summary defects);
  - `dedupe` (the same class or concern as another finding — including a **"Needs a closer look"**
    verdict rationale that restates an open inline thread — so link that thread or review);
  - `track` (out of scope: open an issue with a repro; for an unthreaded **"Needs a closer look"**
    concern, only after meeting the step 1 empirical bar);
  - `decline` (evidence required; for an unthreaded **"Needs a closer look"** concern, only after
    meeting the step 1 empirical bar).
- **Severity:**
  - High: wrong results, a hang, a panic, data loss, or security.
  - Medium: incorrect edge behavior or misleading docs.
  - Low: test quality or style.
- **Owner:** the lowest layer that introduced the code. In a stack, fix it there and let the change
  flow up. Never patch a higher layer for a lower layer's defect.

### 2. Root cause and why it was missed

Two sentences, per [`harvest-lesson`](../harvest-lesson/SKILL.md) step 1:

- **Root cause:** the concrete mechanism.
- **Escape:** which test, gate or review should have caught it, and why it did not. Classify it as
  one of these:
  - *test gap*: the axis or path was never exercised;
  - *weak oracle*: a test ran the path but could not fail
    ([`audit-test-honesty`](../audit-test-honesty/SKILL.md));
  - *gate gap*: a check existed but its scope excluded this case;
  - *environment gap*: the path is only reachable in CI, on live SQL Server, or on another platform;
  - *spec ambiguity*: see [`spec-ambiguity-ledger`](../spec-ambiguity-ledger/SKILL.md);
  - *carve/merge defect*: introduced while splitting, rebasing, or resolving a merge.

### 3. Hunt variants

Run [`variant-hunting`](../variant-hunting/SKILL.md) on the class, not on the line. Look for the same
mechanism in sibling request paths, crates and bindings, and in every layer of a stack. Record
each candidate as covered, gap (add a test), or bug (fix now, or track with a repro).

### 4. Fix

- Make the smallest change that fixes the class at its owner, with an independent-oracle regression
  test that fails on the pre-fix code (falsify it).
- Fix every in-scope variant in the same change.
- Validate with `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1` and the targeted `cargo nextest`
  suites. In a stack, rebase the upper layers bottom-up and re-run their checks.
- Quote each check's exit code from its full log, run on the final head. A filtered or remembered
  pass is not evidence.

### 5. Prevent recurrence

A **prevention** is a durable change to guidance (a skill, instruction, agent or prompt) or to an
automated gate, so the next author, reviewer or agent recognizes the *class* and writes the right
tests up front. It names four things:

- the generic **pattern**, with no function, test or PR names;
- the **audit question** that exposes it;
- the **required test shape** that pins it;
- its **home**: the file and section, plus the commit.

The step-4 regression test is evidence that this fix works, not prevention. In the same change,
land the guidance in the home for the escape class
([`harvest-lesson`](../harvest-lesson/SKILL.md) step 4):

| Escape | Guidance home |
|---|---|
| Test gap | The crate's `.github/instructions/` file (the rule and its test shape), and the missed axis in [`variant-hunting`](../variant-hunting/SKILL.md) step 1 |
| Weak oracle | The smell and its mutant in [`audit-test-honesty`](../audit-test-honesty/SKILL.md) |
| Gate gap | The CI step, lint or script check, widened; the evidence it requires in [`definition-of-done`](../definition-of-done/SKILL.md) |
| Environment gap | A local or CI job that reaches the path, named in the crate's instructions; the transport axis in [`variant-hunting`](../variant-hunting/SKILL.md) step 1; a test leg per transport, or a named gap, in [`definition-of-done`](../definition-of-done/SKILL.md) |
| Spec ambiguity | A [`spec-ambiguity-ledger`](../spec-ambiguity-ledger/SKILL.md) entry plus a spec-cited comment |
| Process or carve defect | The skill or instruction that owns the step that failed |

When a reviewer could have caught the class, also add its audit question to
[`code-review`](../code-review/SKILL.md) "Where Reviews Have Failed to Look".

**Verify any "already covered" claim before skipping a guidance update.** Do not cite an existing
rule as already covering an escaped class without re-reading its exact text and checking that it
explicitly names all three pieces — the generic **pattern**, the **audit question**, and the
**required test shape** — for the specific mechanism that escaped. If the cited rule does not name
them, it did not cover the class: tighten the rule or add a dedicated entry. If the cited rule
already *did* name all three yet the bug still slipped through, explain in the reply why the rule
was not applied and strengthen the gate, checklist, or wording so the escape cannot repeat.

Before pushing, apply each prevention that lands in the round to the round's own diff: audit all of
the changed code for the pattern the new guidance names, not only the spot the finding named.

### 6. Reply

For inline threads, reply inside the thread, not as a top-level PR comment. For unthreaded
**"Needs a closer look"** concerns (concerns not covered by an open inline thread, which have no
inline thread to reply to or resolve), record each finding's disposition in the PR description
(or in one concise PR comment to keep the round's record in the PR conversation) rather than
leaving the summary silently unaddressed. A verdict concern `dedupe`d to an open inline thread
is answered in that thread and needs no separate PR-level note.

Use the same decision format for both inline replies and recorded summary dispositions. For `fix`,
use brief, technical, executive bullets: at most six one-line bullets for the core fields below,
plus a conditional **Alternatives considered** bullet when several fixes are viable (seven
top-level bullets max).

- **Fix:** what changed (`sha`)
- **Root cause:** the mechanism
- **Why missed:** escape class, then the specific gap
- **Variants:** how many were found, then fixed / tracked #issue / none
- **Regression test:** the test that failed before the fix, and how it was falsified
- **Prevention:** pattern → home § section (`sha`)
- **Alternatives considered:** *(only when several fixes are viable)* options not chosen with the
  concrete reason for each, why the chosen fix wins, and what would make another option worthwhile
  later

On `fix` entries, include **Alternatives considered** whenever a finding offers or implies more
than one reasonable fix (including fixes suggested by the reviewer), and omit it for single-fix
findings. Keep the other bullets brief; **Alternatives considered** may use concise sub-bullets
when comparing multiple options.

For `decline`, give only **Decision** and **Evidence** bullets; for `dedupe`, link the owning
thread or review; for `track`, link the tracking issue and state why it is out of scope — none of
these use **Alternatives considered**. When recording `track` or `decline` for an unthreaded
**"Needs a closer look"** concern, include the evidence required by the step 1 empirical bar.
Resolve a `fix` thread — or record an unthreaded summary `fix` disposition — only after the fix is
pushed and its validation is green.

After a round, give the author one summary: per PR, counts by decision and escape class, plus the
preventions that landed, listed by home (file and section).

## Validate

- Inline review threads and every Copilot **"Needs a closer look"** review summary were inspected.
  Every inline thread — and every distinct concern in a **"Needs a closer look"** verdict rationale
  — has a triage row and a decision (marked `dedupe` to its open inline thread when already
  covered, or triaged as an unthreaded finding).
- No inline thread is resolved without a pushed, validated fix or a stated reason, and every
  unthreaded **"Needs a closer look"** finding has its disposition recorded in the PR description
  or a concise PR comment (for `fix`, only after the fix is pushed and its validation is green; for
  `track` or `decline`, only after meeting the step 1 empirical bar and recording its evidence).
- Each fix has a falsified regression test. Each variant is fixed, tested, or tracked.
- A prevention landed in the same change for every escaped class.
- Prevention names a pattern and a guidance home, never a specific test or function.
- Inline replies and recorded summary dispositions follow their decision's format, link the commits,
  tests and issues, and, on `fix` entries, include **Alternatives considered** whenever a finding
  offers or implies more than one reasonable fix (and omit it for single-fix findings).
