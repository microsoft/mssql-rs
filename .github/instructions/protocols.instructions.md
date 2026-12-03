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

## Local-Only Spec Copies (`docs/protocols/.local/`)

- `docs/protocols/.local/` is gitignored and holds optional offline Markdown conversions
  (`MS-TDS.md`, `MC-SMP.md`, `section-index.md`) of Microsoft Open Specifications documents.
- **Do not commit** full Open Specifications copies or hand-edit files inside `docs/protocols/.local/`.
- When present locally, use `docs/protocols/.local/section-index.md` to verify exact `MS-TDS` /
  `MC-SMP` section numbers before citing them in code comments or tests (see
  [`spec-cited-comments`](../skills/spec-cited-comments/SKILL.md)); otherwise consult the official
  links in `docs/protocols/README.md`.

