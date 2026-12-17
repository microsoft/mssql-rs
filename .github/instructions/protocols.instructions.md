---
description: "Use when reading or updating files under docs/protocols/ (protocol reference index, spec-ambiguities.md, and optional local Open Specifications copies in docs/protocols/.local/)."
applyTo: "docs/protocols/**"
---

# Protocol Docs Instructions

## Committed Files

- [`docs/protocols/README.md`](../../docs/protocols/README.md) links to the official Microsoft
  Learn `[MS-TDS]` and `[MC-SMP]` specifications and explains the local-only cache layout.
- [`docs/protocols/spec-ambiguities.md`](../../docs/protocols/spec-ambiguities.md) is
  hand-maintained and managed via [`spec-ambiguity-ledger`](../skills/spec-ambiguity-ledger/SKILL.md).
  - Consult it by section number before implementing a protocol section.
  - Record only empirically verified spec ambiguities or real SQL Server / reference-driver
    contradictions, sorted by document (`MS-TDS`, then `MC-SMP`) and section number, with an
    authoritative source and a pinned `mssql-rs` test.
  - When carving a protocol feature across multiple PRs, land each ledger entry — and each clause
    of a resolution — only in the PR whose code and tests pin it at that commit; audit every
    **Resolution** claim, **Pinned by** file/test path, and companion design-doc bullet against
    the PR's diff so no unlanded behavior or absent file is described as current.
  - When justifying a tuned protocol policy in the ledger or a companion design doc, include the
    measurements for the exact parameter points the policy actually reaches, verify every reported
    percentage, ratio, and repetition spread directly against the raw numbers, state transparently
    which thresholds are analytically derived rather than swept, and record intentional wire
    divergences from reference drivers (`msodbcsql`, `Microsoft.Data.SqlClient`) explicitly.

## Local-Only Spec Copies (`docs/protocols/.local/`)

- `docs/protocols/.local/` is gitignored and holds optional offline Markdown conversions
  (`MS-TDS.md`, `MC-SMP.md`, `section-index.md`) of Microsoft Open Specifications documents.
- **Do not commit** full Open Specifications copies or hand-edit files inside `docs/protocols/.local/`.
- When present locally, use `docs/protocols/.local/section-index.md` to verify exact `MS-TDS` /
  `MC-SMP` section numbers before citing them in code comments or tests (see
  [`spec-cited-comments`](../skills/spec-cited-comments/SKILL.md)); otherwise consult the official
  links in `docs/protocols/README.md`.
- **Recreating or refreshing from the web:** if `docs/protocols/.local/` is missing when offline
  lookup is needed, or when the user asks to update the local spec copies, follow
  [`docs/protocols/README.md#recreating-or-updating-the-local-spec-cache`](../../docs/protocols/README.md#recreating-or-updating-the-local-spec-cache)
  to fetch the latest Published Version DOCX from the official `[MS-TDS]` and `[MC-SMP]` Microsoft
  Learn pages, convert them with recomputed `Heading1`–`Heading6` section numbers, regenerate
  `section-index.md`, delete temporary `.docx` downloads, spot-check known sections (`MS-TDS
  2.2.1.7`, `MS-TDS 2.2.3.1.3`, `MC-SMP 2.2.1`), and verify `git status` remains clean.
