---
name: curate-agent-guidance
description: Audit and deduplicate repository Copilot skills and instructions without losing requirements or checks that must remain visible to their original audience. Use for explicit guidance curation requests, not as a side effect of code review or feature work.
---

# Curate agent guidance

Optimize for clear, actionable guidance in each loading context, not a byte target. When no safe consolidation is available, report a no-op and do not open a PR.

## 1. Pin and inventory

- Use the requested base, or resolve the default branch to an immutable commit. Record the SHA. Work in a disposable snapshot; leave the active checkout untouched.
- Read the editable allowlist — `.github/copilot-instructions.md`, `.github/instructions/*.instructions.md`, and `.github/skills/**/SKILL.md` — and inventory each file as change, retain, or flag. Read linked companion documents (non-`SKILL.md` files under `.github/skills/**`, such as [`code-review/posting.md`](../code-review/posting.md)), `.github/prompts/*.prompt.md`, `.github/agents/*.agent.md`, and docs outside `.github/` as read-only context when needed to establish ownership or loading behavior; do not edit them unless the request explicitly places them in scope (flag follow-ups in the audit report instead).
- Search the full pinned tree for inbound references to affected paths, anchors, headings, and numbered rules. Session history, if available and authorized, can suggest candidates; edits and edit frequency do not establish persistent duplication. Do not copy transcript contents into deliverables.

## 2. Decide what can be consolidated

- Compare requirements clause by clause: trigger, audience, required action, exceptions, failure handling and evidence. Keep the detailed rule in its owning document, as mapped by the guidance-home table in [`address-review-feedback`](../address-review-feedback/SKILL.md) step 5 (or by repo-wide, `applyTo`, or skill scope for general conventions); the [`code-review`](../code-review/SKILL.md#where-reviews-have-failed-to-look) "Where Reviews Have Failed to Look" audit question that step requires is a retained local check, not a duplicate. Keep an actionable local check wherever the original audience might not load that owner. A link does not load a skill or an `applyTo` instruction.
- Inline consolidation is safe when all conditions survive. Cross-file consolidation is safe only when each affected loading context retains enough guidance to act without guessing. Keep intentional reinforcement when it serves a distinct role, such as an author's implementation rule and a reviewer's audit question.
- A merge can narrow a rule even when every clause of it survives: the new wording covers fewer actions, triggers or boundary cases; a general rule moves under a heading or bullet that carries a condition; an item leaves its list without the condition or test oracle the list shared; or examples become a closed list. *Audit question:* what did each old rule cover, required tests included, that the new text, read with every heading above it, does not? *Required test shape:* walk one representative case per distinct obligation in the old rules through the candidate, plus a case that only one old rule caught wherever one exists. Exact duplicates have none: show why they are equivalent. Put a condition on the rules it governs, not on a heading they share with others. A script that compares clauses takes its expectations from the base rather than the candidate, includes the headings above each rule, gives a reason for each rewording it accepts, and fails on one mutant of each kind.
- Preserve policy, permissions, escalation, frontmatter, and public references. Flag stale facts, conflicts, and uncertain ownership separately; do not resolve them as cleanup. Do not delete, rename, or broaden the scope of guidance by default.

**Example:** Pipeline author instructions can own the full deadline and teardown rules. The review skill must still say what to check on a `scripts/test_*.py`-only change, where `.pipeline/**` instructions do not load. Replace the repeated explanation with a standalone reviewer check, not just a link.

## 3. Verify and deliver

- Map each changed requirement from old location to new location or retained local check. Walk representative author, reviewer, and conditional-load scenarios; include at least one that does not load the canonical owner when cross-file consolidation is proposed.
- Check that every changed path stays within the step 1 editable allowlist (step 1 read-only context files — linked companions, prompts, agents, and docs outside `.github/` — remain read-only unless explicitly requested), and check frontmatter, links, inbound references, and whitespace. Run the checks in [`.github/workflows/github-frontmatter.yml`](../../workflows/github-frontmatter.yml) on the baseline and candidate. Replay the patch on a clean copy of the exact base and verify it reproduces the candidate. Report any failed or unavailable checks; do not present an unverified candidate as ready.
- Generate a patch as an intermediate verification artifact. Deliver an audit report with the base SHA, changed/retained files, rationale, requirement mapping, loading scenarios, unresolved findings, and before/after bytes and lines. Byte savings are not token counts or evidence of better model behavior.
- If this run is explicitly configured or requested to publish a PR, and the candidate has meaningful changes and all required checks pass, publish those verified changes as a **draft PR** following [`.github/instructions/pr-workflow.instructions.md`](../../instructions/pr-workflow.instructions.md) (including a linked issue or work item for [`.github/workflows/pr-linked-issue-check.yml`](../../workflows/pr-linked-issue-check.yml)). Include the audit summary and validation evidence in its description. Do not open a PR for a no-op or failed/unverified candidate. Otherwise, deliver the patch and report without publishing.
- Never merge the PR or mark it ready for review. Do not create a schedule unless separately requested.
