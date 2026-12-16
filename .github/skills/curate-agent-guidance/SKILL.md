---
name: curate-agent-guidance
description: Audit and deduplicate repository Copilot skills and instructions without losing requirements or checks that must remain visible to their original audience. Use for explicit guidance curation requests, not as a side effect of code review or feature work.
---

# Curate agent guidance

Optimize for clear, actionable guidance in each loading context, not a byte target. When no safe consolidation is available, report a no-op and do not open a PR.

## 1. Pin and inventory

- Use the requested base, or resolve the default branch to an immutable commit. Record the SHA. Work in a disposable snapshot; leave the active checkout untouched.
- Read `.github/copilot-instructions.md`, `.github/instructions/*.instructions.md`, and `.github/skills/**/SKILL.md`. Read linked companion documents when needed to establish ownership or loading behavior. Inventory each in-scope file and record whether to change, retain, or flag it.
- Search the full pinned tree for inbound references to affected paths, anchors, headings, and numbered rules. Session history, if available and authorized, can suggest candidates; edits and edit frequency do not establish persistent duplication. Do not copy transcript contents into deliverables.

## 2. Decide what can be consolidated

- Compare requirements clause by clause: trigger, audience, required action, exceptions, failure handling and evidence. Keep the detailed rule in its owning document. Keep an actionable local check wherever the original audience might not load that owner. A link does not load a skill or an `applyTo` instruction.
- Inline consolidation is safe when all conditions survive. Cross-file consolidation is safe only when each affected loading context retains enough guidance to act without guessing. Keep intentional reinforcement when it serves a distinct role, such as an author's implementation rule and a reviewer's audit question.
- Preserve policy, permissions, escalation, frontmatter, and public references. Flag stale facts, conflicts, and uncertain ownership separately; do not resolve them as cleanup. Do not delete, rename, or broaden the scope of guidance by default.

**Example:** Pipeline author instructions can own the full deadline and teardown rules. The review skill must still say what to check on a `scripts/test_*.py`-only change, where `.pipeline/**` instructions do not load. Replace the repeated explanation with a standalone reviewer check, not just a link.

## 3. Verify and deliver

- Map each changed requirement from old location to new location or retained local check. Walk representative author, reviewer, and conditional-load scenarios; include at least one that does not load the canonical owner when cross-file consolidation is proposed.
- Check the changed-path allowlist, frontmatter, links, inbound references, and whitespace. Run the repository's relevant documentation checks on the baseline and candidate. Replay the patch on a clean copy of the exact base and verify it reproduces the candidate. Report any failed or unavailable checks; do not present an unverified candidate as ready.
- Generate a patch as an intermediate verification artifact. Deliver an audit report with the base SHA, changed/retained files, rationale, requirement mapping, loading scenarios, unresolved findings, and before/after bytes and lines. Byte savings are not token counts or evidence of better model behavior.
- If this run is explicitly configured or requested to publish a PR, and the candidate has meaningful changes and all required checks pass, publish those verified changes as a **draft PR**. Include the audit summary and validation evidence in its description. Do not open a PR for a no-op or failed/unverified candidate. Otherwise, deliver the patch and report without publishing.
- Never merge the PR or mark it ready for review. Do not create a schedule unless separately requested.
