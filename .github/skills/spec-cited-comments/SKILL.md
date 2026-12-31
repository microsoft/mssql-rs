---
name: spec-cited-comments
description: Ensure protocol and driver-semantics comments cite their authoritative source — an
  MS-TDS or MC-SMP section number (verified against docs/protocols/.local/section-index.md or the
  official specs in docs/protocols/README.md), a reference-driver file, or
  docs/protocols/spec-ambiguities.md. Use when writing or reviewing wire-format, framing, token,
  type, or reference-parity code in mssql-tds, mssql-mock-tds, and sibling crates.
---

# Spec-Cited Comments

Every comment explaining wire format or protocol/parity semantics should cite its authoritative
source so a reader can verify it directly. Keep comments brief and high-signal — explain *why* and
cite the source, never narrate obvious Rust code (see `.github/copilot-instructions.md` "No AI Slop").

## When this applies

- Wire-level encoding/decoding, packet framing, token parsing, type layouts, and `MC-SMP` / MARS
  state machines in `mssql-tds` and `mssql-mock-tds`.
- Reference-driver parity rules in `mssql-odbc` (`msodbcsql`) or high-level driver semantics in
  `mssql-rs` / `mssql-py-core` / `mssql-js`.

Do not force citations onto mechanical Rust helpers with no protocol rule.

## How to find the citation

1. **Protocol sections:** search `docs/protocols/.local/section-index.md` and verify the exact
   section text in `docs/protocols/.local/MS-TDS.md` or `MC-SMP.md` when present locally (otherwise
   consult the official links in [`docs/protocols/README.md`](../../../docs/protocols/README.md)).
   - Format: `MS-TDS 2.2.6.4` or `MC-SMP 2.2.1` (prefer the most specific section number).
2. **Known spec traps:** if the behavior resolves an ambiguity or server contradiction, also cite
   [`docs/protocols/spec-ambiguities.md`](../../../docs/protocols/spec-ambiguities.md) — and verify
   that the cited `## <Doc> <Section>` entry already exists in that file at this commit (or land
   the entry in the same PR, scoped strictly to files/symbols/tests present at this commit).
3. **Reference drivers:** cite the driver and symbol/location when matching non-spec parity (e.g.
   `msodbcsql` file/function or `Microsoft.Data.SqlClient` method).
4. **Local design choices:** when no spec or reference rule mandates the choice, state the *why*
   directly rather than inventing a citation.

## Format examples

- Module/type docs:
  ```rust
  //! Session Multiplex Protocol header — MC-SMP 2.2.1.
  ```
- Field/endianness/magic-constant comments:
  ```rust
  writer.write_u16::<BigEndian>(length)?; // MS-TDS 2.2.3.1.3: packet length is big-endian
  const SMP_ID: u8 = 0x53; // MC-SMP 2.2.1: SMID magic byte
  ```
- Non-obvious server trap (when an entry is recorded in the ledger):
  ```rust
  // MS-TDS X.Y.Z: <verified server behavior> — see docs/protocols/spec-ambiguities.md
  ```

## Validate

- Byte-level constants, endianness choices, and protocol branches cite a verified section number or
  reference source.
- Every cited `MS-TDS` / `MC-SMP` section number is verified against
  `docs/protocols/.local/section-index.md` (when present) or the official specification, and its
  text states the claim the comment cites it for, not only the topic: a message's section can
  leave a field of the token that answers it to that token's own section.
- Every `docs/protocols/spec-ambiguities.md` citation in the diff resolves to an existing
  `## <Doc> <Section>` heading in `docs/protocols/spec-ambiguities.md` at this commit, with zero
  unlanded files or test names in its `Pinned by` list.
- A comment that names a specific ledger entry quotes its heading exactly as written in
  `docs/protocols/spec-ambiguities.md`, so a text search for the quoted name finds the entry.
- Comments stay concise and explain *why* rather than restating Rust syntax.
- Do not present an unverified defensive wire-behavior test or branch as observed SQL Server
  behavior; cite the empirical probe or spec section when verified, and otherwise label it
  explicitly as a defensive case.
