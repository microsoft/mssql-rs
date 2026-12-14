---
description: "Use when modifying the mssql-mock-tds test server: its TDS handling, its configuration knobs, or the tests that pin them."
applyTo: "mssql-mock-tds/**"
---

# mssql-mock-tds Instructions

Crate-specific rules for the `mssql-mock-tds/` test server. Follow repository-wide conventions in
[copilot-instructions.md](../copilot-instructions.md).

Client tests across the workspace treat this server as their oracle. A mock that silently tolerates
what a peer must not send, or accidentally sends what SQL Server never would, lets every client
test above it pass against behavior the protocol forbids. Deliberately non-conformant or
adversarial server responses used to test client rejection of broken or malicious servers are
welcome, but must be explicit opt-in fault-injection knobs rather than default behavior.

## A strict oracle

- **Validate peer input against the spec.** When adding or changing request parsers or protocol
  checks, verify the rules `[MS-TDS]` puts on the client and follow the server reaction the spec
  names (closing the connection or rejecting the request as required) rather than silently falling
  back to defaults (`unwrap_or`, `.ok()`, or catch-all match arms) on malformed packets.
- **Settle a request's state however it ends.** A request ends answered, failed, rejected,
  withdrawn by `EOM | IGNORE`, or cancelled by `ATTENTION` (MS-TDS 2.2.1.7), and an `ATTENTION`
  can come before its response starts, after its first part, or after its end. Whatever the
  request leaves owed is settled on each exit as SQL Server settles it, not dropped (record
  verified server-ordering traps in
  [`docs/protocols/spec-ambiguities.md`](../../docs/protocols/spec-ambiguities.md)). Test that the
  next request still succeeds after each exit.
- **Emit conformant server output by default, in every state.** Unless a test explicitly enables a
  server-side fault-injection knob to exercise client handling of broken or malicious servers,
  every site that writes a packet — responses, acknowledgments, server-initiated close, timers,
  and background tasks included — stays conformant in every connection state and under every hold,
  stall, and delay option (for example, respecting the negotiated packet size in MS-TDS 2.2.3.1.3).
- After prepending or appending response tokens, does the actual buffer's header-inclusive length
  fit the advertised limit, not merely its decoded integer field? Test immediately below, at and
  above that transformed boundary, including an oversized buffer with a wrapped length field;
  rejection must leave the unsent packet unchanged.

## Combinations, not single knobs

- When adding or changing a configuration knob (delays, close-after, errors, info tokens, TLS,
  redirection, session recovery, or explicit fault injection), test its combinations with other
  knobs acting on the same response path. Each row asserts both effects, and unsupported
  combinations fail loudly instead of silently dropping one effect. A setter that resets other
  settings documents that behavior, and a test pins it.
- Keep package-facing inventory tables and limitations in
  [`mssql-mock-tds/README.md`](../../mssql-mock-tds/README.md) in step with public modules and
  supported behavior, using absolute links.

## Validation

- `cargo nextest run --frozen -p mssql-mock-tds`, plus
  `cargo nextest run --frozen -p mssql-tds --test test_mock_server` (and any ignored
  reference-driver tests documented in [`mssql-mock-tds/README.md`](../../mssql-mock-tds/README.md)
  when the .NET SDK is installed; TLS runs need the test certificates).
- `cargo bfmt` and `cargo bclippy` for the workspace (or `.\scripts\bfmt.ps1` and
  `.\scripts\bclippy.ps1`), and run `cargo fmt -- --check` and
  `cargo clippy --frozen --all-features --all-targets -- -D warnings` inside `mssql-mock-tds-py/`
  when modifying it.
