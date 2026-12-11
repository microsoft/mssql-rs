---
description: "Use when modifying the mssql-mock-tds test server: its TDS and SMP handling, its configuration knobs, or the tests that pin them."
applyTo: "mssql-mock-tds/**"
---

# mssql-mock-tds Instructions

Crate-specific rules for the `mssql-mock-tds/` test server. Follow repository-wide conventions in
[copilot-instructions.md](../copilot-instructions.md).

Client tests across the workspace treat this server as their oracle. A mock that tolerates what a
peer must not send, or sends what SQL Server never would, lets every client test above it pass
against behavior the protocol forbids.

## A strict oracle

- **Check every rule the spec puts on the peer.** For each MUST or SHOULD that `[MS-TDS]` or
  `[MC-SMP]` places on the client, the mock checks it and records the violation in one central
  list. Where the spec names the server's reaction, the mock follows it as well: it closes the
  connection (MC-SMP 3.1.5.1, 3.1.7) or rejects the request (MS-TDS 2.2.5.3.3) as required. Only
  a rule whose server reaction is unverified is recorded and answered as before. A deviation a
  server may tolerate is recorded and the connection kept; the list's documentation names every
  tolerated kind.
- **A parse failure is a violation.** Every path that rejects peer input or reads it as a default —
  an `Err` arm, `unwrap_or`, `.ok()`, a catch-all match arm — records what the peer broke before the
  mock answers. The stream definitions count as rules: a message that breaks its grammar (a length
  that does not fit, a required header missing, text of an odd byte count, data in a packet whose
  type carries none) is recorded like a MUST. Check every packet type, not only those whose body
  the mock parses.
- **Settle a request's state however it ends.** A request ends answered, failed, rejected,
  withdrawn by EOM | IGNORE or cancelled by ATTENTION (MS-TDS 2.2.1.7), and an ATTENTION can come
  before its response starts, after its first part or after its end. Whatever the request leaves
  owed, such as a reset acknowledgment, is settled on each as SQL Server settles it, not dropped:
  a request cancelled before its response starts still sends its acknowledgment, ahead of the
  DONE_ATTN ([`docs/protocols/spec-ambiguities.md`](../../docs/protocols/spec-ambiguities.md)).
  A test sends the next request after each.
- **Emit only what a server may send, in every state.** Every site that writes a packet or frame
  — responses, acknowledgments, the server's own close, timers and background tasks included —
  stays conformant in every session state (open, after its own FIN, after an error) and under
  every hold, stall and delay option: no packet longer than the negotiated size
  (MS-TDS 2.2.3.1.3), nothing after its own FIN, and one FIN per session
  (MC-SMP 3.1.5.1.1-3.1.5.1.3).
- **Tests that expect success prove the client conformed.** They assert that no violation was
  recorded, not only that the client got its answer.
- Known gap: the non-MARS path records no violations yet (#989).
- Known gap: RPC parameters and transaction manager payloads are not parsed, so their breaches go
  unrecorded (#999).

## Tables, not single cells

- A new or changed receive rule joins the receive-rule matrix: packet type × session state ×
  rule, each row asserting the exact frames sent back and the violations recorded
  ([`protocol-to-tests`](../skills/protocol-to-tests/SKILL.md)).
- A new emitting site joins the send-order table: every site that writes a frame × every hold,
  stall and delay option, each row asserting the exact frames.
- A new knob joins the cross-product of the knobs acting on the same response or frame path
  (delays, close-after, update counts, server-close triggers, split or empty end-of-message
  output, stalls, reset flags). Each row asserts both effects, and a combination the mock does not
  support fails loudly instead of dropping one effect. A setter that resets other settings says so
  in its documentation, and a test pins it.

## Validation

- `cargo nextest run --frozen -p mssql-mock-tds`, plus any ignored reference-driver tests
  documented in [`mssql-mock-tds/README.md`](../../mssql-mock-tds/README.md) when the .NET SDK is
  installed (TLS runs need the test certificates).
- `cargo bfmt` and `cargo bclippy` for the workspace (or `.\scripts\bfmt.ps1` and
  `.\scripts\bclippy.ps1`), and run `cargo fmt -- --check` and
  `cargo clippy --frozen --all-features --all-targets -- -D warnings` inside `mssql-mock-tds-py/`
  when modifying it.
