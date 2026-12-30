---
description: "Use when creating, updating, reviewing, or merging mssql-rs pull requests. Covers draft PRs, work item links, Copilot review, validation pipelines, auto-merge, and author-owned merges."
name: "mssql-rs PR Workflow"
applyTo: "**"
---

# mssql-rs PR Workflow

Follow this workflow for pull requests in `microsoft/mssql-rs`.

## PR scope

- Keep each PR focused on one logical, independently reviewable change.
- Include the tests and documentation needed for that change; put unrelated fixes, refactoring, and formatting in separate PRs.
- Multiple related issues may be addressed together when they form one cohesive change.
- Name every crate or component the PR touches in its description, including test-only changes, so reviewers can tell whether a stated "no behavior change" claim covers it.
- Verify any claim that a PR does or does not overlap another open PR with a test merge (`git merge-tree --write-tree <head> <other-head>`), not by comparing which files change behavior: doc-only hunks conflict too. When they overlap, say in both PRs which text the second-merged PR must keep.

## Draft-first PRs

- Create pull requests in draft mode first.
- Link the related GitHub issue or Azure DevOps Board work item in the PR description.
- Fill out the PR template and keep the checklist current.
- Run the relevant local validation before marking the PR ready for review. At minimum, use the repo checklist: `cargo bfmt`, `cargo bclippy`, and `cargo btest`. Use the broader repo scripts when changes affect areas outside the main workspace.
- Request a Copilot review if that option is available.
- Address Copilot and human review feedback with the [`address-review-feedback`](../skills/address-review-feedback/SKILL.md) skill (triage, root cause, variant hunt, fix, prevention, brief in-thread reply or recorded summary disposition) before marking the PR ready for review (and on each subsequent review round).
  - Triage every Copilot **"Needs a closer look"** verdict rationale, even when open inline threads are listed (older threads carry over while the verdict can name a distinct unthreaded concern): mark any concern already covered by an open inline thread as `dedupe` (linking that thread); otherwise triage it as an unthreaded finding (`fix`, `track`, `dedupe`, or `decline`) and record its disposition before marking the PR ready for review. Do not dismiss unthreaded concerns as environment or scope limitations — `track` and `decline` require meeting the empirical bar in [`address-review-feedback`](../skills/address-review-feedback/SKILL.md) step 1 and recording its evidence.
- Watch PR validation pipelines and fix any failures.
- Iterate until all feedback is addressed and validation passes on the latest commit.
- Update the PR description to reflect the latest changes.
- Mark the PR as ready for review only after the latest commit has passing validation and the author has completed a self-review.
- Request human review after the PR is ready for review.

## Merge ownership

- The PR author owns the merge.
- Do not merge someone else's PR.
- If the author is ready for the PR to merge before required approvals or checks are complete, the author should enable auto-merge so GitHub merges it when requirements are satisfied.
- Do not ask another developer to manually merge a PR on the author's behalf.

## Workflow diagram

```mermaid
flowchart TD
    A[Make changes] --> B[Create draft PR]
    B --> C[Link GitHub issue or ADO work item]
    C --> D[Run local checks and PR validation]
    D --> E[Request Copilot review if available]
    E --> F[Address review feedback per address-review-feedback, and pipeline failures]
    F --> G{All feedback addressed and latest validation green?}
    G -- No --> H[Push fixes]
    H --> F
    G -- Yes --> I[Mark PR ready for review]
    I --> J[Request human review]
    J --> K{Approved and ready to merge?}
    K -- Not yet, author is ready --> L[Author enables auto-merge]
    K -- Yes --> M[Author merges PR]
```
