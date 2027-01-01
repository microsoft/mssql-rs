---
description: >-
  Use when modifying the mssql-mock-tds test server: its TDS and SMP handling,
  its configuration knobs, or the tests that pin them.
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
- **Match SQL Server's response shape per procedure.** Never dispatch prepare-only or unimplemented
  system procedures (such as `sp_prepare`, `sp_cursor*`, or `sp_prepexecrpc`) through a
  row-returning execution path that emits results SQL Server never sends. Model the measured
  response or classify unimplemented spec-valid calls as `UnsupportedByMock`. Does omitting an
  optional argument really match explicit `DEFAULT`, `NULL` or zero? Probe each separately against
  SQL Server alongside the documented value and wrong wire types. Vary the default flag
  independently of the encoded payload. For both name and ID, pin metadata separately from rows,
  diagnostics, output direction, echoed names, NULL versus missing output tokens and subsequent
  execution. Apply each such parameter contract to every procedure sharing the parameter, probed per
  procedure: a by-value output handle must not run or release anything, and error states differ.
  Validate the full request before reporting a procedure error; it must not allocate a handle or
  count as malformed framing.
- **Reject spec-valid input the mock does not execute as a mock limitation, never as a client
  violation.** Such input includes unimplemented system procedures, multi-command request batching,
  and unimplemented TDS data types (such as `BulkLoad` legacy LOB, `SQL_VARIANT`, or `VECTOR`
  columns, or `RPCRequest` `SQL_VARIANT`, `UDT`, `TVP`, or `VECTOR` parameters).
  - **Validity:** Audit every type ID in the spec table 1:1 against the spec's explicit prohibition
    list (never excluding a type family merely because one client rewrites it), and ask whether a
    validator rejects any type absent from that list as a client violation. The allowed type set
    depends on context: a TVP column can be every type `MS-TDS 2.2.5.5.5.3` does not explicitly
    prohibit (it forbids legacy fixed/non-nullable types), such as CLR `UDT` with
    `UDT_INFO_IN_RPC` + `PLP` cells and `IMAGE`/`TEXT`/`NTEXT` with `TYPE_INFO` + `TYPE_VARBYTE`.
    Path-specific forbidden types like `UDTTYPE`/`TVPTYPE` on `BulkLoad` stay client violations.
  - **Whole-message validation first:** Before classifying the input, validate its full
    metadata/value framing and the entire remaining message (all parameters, trailing commands,
    rows, and terminal tokens), and verify it against the exact `[MS-TDS]` section (and sibling
    `mssql-tds` encoder/decoder) rather than checking only outer byte bounds: every token ID,
    parameter/column flag bit, context-specific allowed type set, header format/version,
    required-zero field (such as TVP `DbName` and `ColName`), identifier length cap, max-length
    bound (such as 2 GB `MAX_LONG_LOB_BYTES` and 8,009-byte `sql_variant`), optional-name rule, and
    per-base-type property/value width and discrete value domain (such as `DECIMAL`/`NUMERIC` sign
    `0x00`/`0x01`, `BIT`/`BITN` `0x00`/`0x01`, and date and time values within the ranges SQL Server
    accepts, including `DATETIMEOFFSET` offsets within ±840 minutes and its local time, per
    `MS-TDS 2.2.5.5.1.8`, consistently across RPC, TVP, BulkLoad, and `sql_variant`).
  - **Flag bits:** Verify each bit against that exact structure's own bit chart rather than a
    sibling token's. For example, TVP `StatusFlags` require clear `fByRefValue` and `fDefaultValue`
    per `MS-TDS 2.2.6.6` while ignoring `FRESERVEDBIT` per `2.2.5.1`; `TVP_COLMETADATA` ignores
    `usReserved` bits 10–15 including `0x0800` per `MS-TDS 2.2.5.5.5.1`; and BulkLoad `COLMETADATA`
    / RPC `StatusFlags` reject unnegotiated `fEncrypted` per `MS-TDS 2.2.7.4` / `2.2.6.6`.
  - **Classification:** Close valid unimplemented input cleanly with
    `ProtocolError::UnsupportedByMock` and zero recorded client protocol violations, reserve
    `ProtocolError::Protocol` strictly for malformed wire syntax, and document the gap in
    `mssql-mock-tds/README.md` under `Current limitations`.
  - **Tests:** Cover spec-valid unimplemented inputs (including non-NULL payloads, optional metadata
    tokens, omitted defaulted cells, empty optional names, and CLR `UDT` and `IMAGE`/`TEXT`/`NTEXT`
    TVP columns) asserting zero client violations, separately from truncated or malformed metadata,
    values, and tails.
- **Separate storage width from numeric range.** Can a padded value fit its precision and a
  shorter one exceed it? For `DECIMAL`/`NUMERIC`, treat the declared maximum only as a bound
  on encoded width, valid even below the precision's usual width, and accept compact
  and zero-padded 5/9/13/17-byte values including sign (see `docs/protocols/spec-ambiguities.md`,
  `MS-TDS 2.2.5.5.1.6`). Cross both signs and every fitting width with unscaled magnitudes
  `10^p - 1` and `10^p` across RPC, TVP, BulkLoad and `sql_variant`; test excess width
  separately, and each declared maximum below the precision's width at both edges of every
  wider precision band rather than a sample of bands.
- **Measure each sibling request and argument form; never model one by analogy.** An outcome
  SQL Server gave one request, such as a refusal beside pending MARS work, says nothing about its
  siblings, and one request type can split on its arguments: a transaction-manager `ROLLBACK` to a
  savepoint fails where a full one succeeds, and an unknown name fails with another error. Ask
  which request types and argument forms a modelled rule covers, and which of them were measured.
  Enumerate them by type and argument (empty, transaction, savepoint, reused, case-differing and
  unknown names; each flag value; inside and outside the state that triggers the rule), measure
  each against SQL Server, pin each with its own test row, and list the unmeasured ones as not
  modelled. Check the spec's sentence against the server too: it can be wrong
  ([`spec-ambiguities.md`](../../docs/protocols/spec-ambiguities.md), `MS-TDS 2.2.6.9`).
- **Give every transport the same verdict and pin whole terminal tokens.** Does the non-MARS path
  close on every validation result the SMP path closes on, before it changes any state? Does a
  test compare a response's full `DONE` bytes, including `CurCmd`, and every token the server
  sends with an error, such as the `ENVCHANGE` ending a transaction? Bound every value range,
  not only lengths: is the largest value the server accepts accepted, and the next one rejected?
  Drive each rejected request down both transports and assert the close and the unchanged state,
  compare each measured response token by token, and pin each range at its maximum and one past
  it in every container that carries the type.
- **Propagate framing, header, and request-body parse errors on every connection and dispatch path,
  preserve buffered bytes across protocol-phase handoffs, and never silently ignore accepted packet
  types.**
  - **Propagation:** Whenever a packet-header, frame, PRELOGIN framing, option-directory, or
    request-body/parameter parser rejects malformed peer input, every connection loop, pre-handshake
    reader (plain, TDS-wrapped TLS, strict TLS, and legacy), mid-delay attention reader, and request
    dispatcher must return `Result` and propagate the error rather than collapsing malformed
    requests into `Ok(None)`, `false`, a lookup-miss `DONE`, or unconsumed bytes pinned at the head
    of the buffer.
  - **PRELOGIN packet framing (`MS-TDS 2.2.3.1.2`):** Accept status `0x00` (multi-packet
    continuation up to `u16::MAX + u16::MAX` = 131,070 bytes, matching the farthest reachable
    `u16 PL_OFFSET + u16 PL_OPTION_LENGTH`) or `0x01` `EOM` only, ignoring undefined status bits.
    Reject `IGNORE`, either reset bit, mid-PRELOGIN packet-type changes, and any EOF or
    non-`PreLogin` packet before PRELOGIN completes — guarded on the phase-completion boolean rather
    than accumulator emptiness so 0-byte EOF, truncated headers, truncated payloads, empty
    continuation packets followed by EOF or `LOGIN7`, and direct `LOGIN7` without `PreLogin` all
    fail.
  - **PRELOGIN option directory (`MS-TDS 2.2.6.5`):** Require a 6-byte `VERSION` token first, the
    `0xFF` `TERMINATOR`, no duplicate or undefined option tokens, all offsets at or after the
    directory and within the body, an exact contiguous non-overlapping partition of the data section
    with no gaps or trailing bytes, NUL-terminated `INSTOPT`, and exact lengths and client value
    domains for every spec-defined option — `ENCRYPTION` rejecting `0x82` and undefined values in
    TDS 7.x while ignoring its 1-byte value in TDS 8.0 strict mode, 4-byte client `THREADID`,
    `MARS`, `TRACEID`, `FEDAUTHREQUIRED` requiring `0x01`, `NONCEOPT` — not only the option being
    extracted.
  - **Phase handoffs:** Whenever a connection transitions between protocol phases (such as
    `PRELOGIN` → `LOGIN7` or `LOGIN7`/`FedAuthToken` → `[MC-SMP]`), reassemble multi-packet `LOGIN7`
    and `FedAuthToken` through `EOM` before replying or switching phases, enforce a message's spec
    maximum (such as `LOGIN7`'s 128K-1 bytes, `MS-TDS 2.2.6.4`) on each buffered packet rather than
    at `EOM`, never discard bytes already read into the previous phase's buffer — and during a
    delayed handshake wait (such as `LOGIN_DELAY_KEY` on a MARS-negotiated connection), recognize
    `Attention` by type and header-only length (MS-TDS 4.10), leaving every other buffered byte
    (valid or malformed `[MC-SMP]` framing) to the next phase: read exact phase lengths or replay
    buffered trailing bytes ahead of the underlying stream so coalesced valid, partial, and
    malformed follow-up frames are handled identically to separate writes. Can malformed next-phase
    bytes mimic cancellation? Test a genuine `Attention` beside a matching type with a wrong length
    and a matching length with a wrong type. Check the login reply and final violation record, not
    just the disconnect. On each transport, withhold the last login packet and check for no reply,
    then send it together with the next phase's frames.
  - **Negotiated configuration:** Whenever a protocol check depends on negotiated configuration
    (such as `MS-TDS 2.2.5.3.3` Trace Activity rejection below TDS 7.4), thread the configured
    version into both multiplexed and non-multiplexed dispatchers rather than relying on a
    hard-coded default inside a helper.
  - **Packet types:** Never silently discard an unfinished multi-packet request when a different
    packet type arrives mid-message (`MS-TDS 2.2.1.7` requires `EOM | IGNORE` before ending an
    incomplete request): reject packet-type changes mid-message with a `ProtocolError` on both SMP
    and non-SMP paths, never accept a request packet type in the header parser without a live
    response or disconnect path, and reject unexpected packet types in the dispatcher rather than
    falling into a wildcard returning `Ok(None)` that stalls clients.
  - **Tests:** Pin each path, malformed PRELOGIN directory (missing/non-first `VERSION`, missing
    `TERMINATOR`, directory-overlapping, pairwise-overlapping, and out-of-bounds option payloads
    alongside valid adjacent ranges, invalid `MARS`), coalesced phase-handoff reads (valid, partial,
    and malformed trailing frames, including under `LOGIN_DELAY_KEY`, on plain, wrapped-TLS and
    strict-TLS listeners), version-gated Trace Activity rejection across SQL batch, RPC, and
    transaction manager requests on both SMP and non-SMP paths, mid-message packet-type change, and
    unexpected packet type with a socket-level test asserting immediate EOF or expected response,
    and test malformed request headers/parameters separately from valid lookup misses so both
    outcomes stay distinct.
- **Continue in-flight packet numbering and route every cancellation exit through response
  finalization.** When a response flushes non-EOM packet(s) before a wait or delay, every exit
  that finishes that response — normal completion and an interrupting `Attention` acknowledgment
  alike — must continue from `next_id` rather than restarting packet numbering at `1`, including
  preserving `next_id` on any replacement in-flight task when repeated `Attention` requests arrive
  before a delayed acknowledgment completes. When a delayed acknowledgment races a held EOM timer,
  decide continuation packet numbering at completion application time (after releasing any
  already-due held EOM) rather than at request arrival time, and test shorter, equal, and longer
  acknowledgment delays against the held-EOM delay alongside repeated `Attention`s before a delayed
  acknowledgment finishes. Likewise, delayed `Attention` exits must flow through the same
  post-dispatch finalization (such as prepending a still-owed `RESETCONNECTION` `ENVCHANGE` and
  asserting packet bounds) instead of early-returning past it, without duplicating an
  acknowledgment already flushed in an earlier partial write. Whenever a non-ignored request carries
  `RESETCONNECTION` or `RESETCONNECTIONSKIPTRAN` (`MS-TDS 2.2.3.1.2`), record reset telemetry and
  clear connection-scoped resettable state (such as prepared statement plans, while keeping
  subsequent handle IDs monotonic) together at request-dispatch time — after `IGNORE` withdrawal
  and independently of whether the `ENVCHANGE` acknowledgment is configured — and verify both that
  applied resets clear pre-reset handles while advancing handle IDs monotonically (with and without
  ack) and that `IGNORE`-withdrawn single- and multi-packet reset requests neither increment reset
  telemetry, emit an ack, nor clear prepared handles. Test delayed
  partial responses interrupted by `Attention` through a packet-sequence oracle (single- and
  multi-packet prefixes), and cross `RESETCONNECTION` with delays and `Attention` across every
  request kind.
- **Keep reads progressing during backpressured writes on multiplexed connections.**
  - **Write scheduling:** Never `.await` blocking transport writes inline inside a multiplexed
    connection's sole frame-reading loop: if a large outbound response fills the transport buffer
    while the peer is uploading on another session before reading results, both sides deadlock
    despite available protocol credit. Queue encoded frames in a cancellation-safe outbound write
    scheduler polled alongside incoming reads in `select!`, and continue draining unread peer
    bytes without dispatching while flushing a connection-closing response.
  - **Queued vs. flushed credit:** Separate queued receive-window credit from transmitted/flushed
    credit, and clear queued/unflushed credit on `FIN`.
  - **Flush checkpoints and frame deferral:** Flush each completed outbound frame in the same turn
    as its final write before yielding back to `select!` or starting the next frame so unbuffered
    transports commit credit and `FIN` completion before `select!` can read peer frames unlocked
    by them. Defer validation of incoming frames that rely on an in-progress `poll_flush` credit,
    `FIN`, or terminal-response EOM checkpoint until `poll_flush` settles while continuing to
    buffer reads and still immediately enforcing genuinely unfinished multi-frame responses,
    queued-`FIN` reuse, and genuinely over-window frames.
  - **`FIN`/`SYN` reuse:** Reject premature session-ID reuse (`SYN`) while a `FIN` frame for that
    SID is still queued (`MC-SMP 3.1.4.4`).
  - **Pending-output checks:** Include both queued and accepted-but-unflushed per-session outbound
    frames (until `poll_flush` succeeds, clearing a session on `FIN`) in every session
    pending-output check: same-session request admission (keeping `Attention` exempt), queued
    request release (checking for connection closure after each released session in deterministic
    SID order), cross-session transaction-refusal checks, and active-request `FIN` telemetry.
  - **Test matrix:** Cover simultaneous multi-KB uploads and multi-KB responses over a
    small-buffer duplex (e.g., 256 bytes) before the peer reads any response bytes (for open and
    connection-closing responses); coalesced separate-frame same-session requests and `Attention`;
    a buffered writer whose `poll_flush` remains pending; a writer that delivers `ACK`, `FIN`, or
    a terminal response EOM inside `poll_flush` before returning `Pending` (legal follow-up
    `DATA`, cross-session `COMMIT`, `FIN`, recycled `SYN`, clean EOF, immediate rejection of
    genuinely over-window frames, and genuinely unfinished multi-frame early-request/`3981`
    enforcement); simultaneously ready queued sessions where one closes the connection; coalesced
    over-window `DATA` frames rejected before credit flushes; legal peer `DATA` immediately ready
    during an unbuffered `ACK` write or while a later session's response is backpressured; and
    premature `FIN`+`SYN` reuse vs. reuse after receiving the `FIN` reply.
- **Stop draining buffered frames/packets and multi-session outbound queues as soon as a
  connection-closing response finishes flushing, and reject EOF with trailing partial-frame bytes.**
  Every frame-draining, packet-draining, and multi-session outbound flush loop must stop
  immediately once a connection-closing session has flushed its final payload (prioritizing
  closing sessions in multi-session flushes) rather than waiting for the outer read loop or
  draining other sessions' queued frames/held EOMs after the closing response. Conversely, EOF
  (`read == 0`) with a non-empty frame buffer (truncated header or truncated payload) must return a
  framing `ProtocolError` rather than treating it as a clean disconnect; test-side frame readers
  must similarly detect clean EOF only before byte 0 and fail loudly on truncated frames or non-EOF
  I/O errors instead of collapsing them with `.ok()?`. Test coalesced closing + follow-up
  frames/packets (same-session and cross-session), simultaneous held EOMs across closing and
  non-closing sessions in both SID orderings, truncated-header and truncated-payload EOFs, and
  partial-frame rejection in test readers.
- **Validate every accepted client request stream against `[MS-TDS]` per-request rules before
  acknowledging it — without blaming conformant clients for optional spec clauses.** Do not accept
  arbitrary placeholder bytes or unvalidated payloads for any request packet type — including
  `BulkLoad` `0x07` (`COLMETADATA -> ROW* -> DONE`, rejecting forbidden `XMLTYPE` `0xF1` / `UDTTYPE`
  `0xF0` / `DECIMALTYPE` `0x37` / `NUMERICTYPE` `0x3F` per MS-TDS 2.2.6.1, matching MS-TDS 2.2.5.4.2
  native `JSONTYPE` `0xF4` without an invented schema byte, and validating terminal `DONE` Status
  flags against MS-TDS 2.2.7.6 across both accepted 8- and 12-byte body widths rather than checking
  length alone) and `TransactionManager` `0x0E` (validating the complete `RequestPayload` for every
  defined `RequestType` per MS-TDS 2.2.6.9 — `ISOLATION_LEVEL`, UTF-16LE name lengths,
  `XACT_FLAGS.fBeginXact`, optional bracketed `[ISOLATION_LEVEL BEGIN_XACT_NAME]` when
  `fBeginXact = 1`, non-empty `SAVE_XACT_NAME`, exact lengths, and zero trailing bytes — rather than
  only checking the 2-byte `RequestType` header); permissive acceptance of malformed streams
  requires an explicit fault-injection knob. Ask whether a validator rejects an optional bracketed
  grammar clause as a client violation, and test valid payloads for every request variant (including
  omitted optional clauses) asserting zero client violations, truncated/partial optional clauses,
  invalid enum/flag values (across every accepted token width), odd/empty names, forbidden types,
  and trailing bytes. Spec-valid requests the mock does not execute follow the mock-limitation rule
  above.
- Does a flag check distinguish `FRESERVEDBIT` (ignore on receipt, MS-TDS 2.2.5.1) from reserved
  fields with no specified receiver action? Test `COMMIT` and `ROLLBACK` with the seven reserved
  `XACT_FLAGS` bits set, both values of `fBeginXact`, and malformed follow-up bytes. Label stricter
  mock choices explicitly and pair each rejection with a valid control.
- **Require exact lengths and checked slice bounds on fixed-width options and headers.** When a
  spec defines an option, header, or TLV payload as `N` bytes, require `length == N` and verify
  `offset + length <= buf.len()` with checked arithmetic — never `length >= N` reading only a
  leading byte. Ask whether an oversized or truncated declared length can be accepted as valid,
  and test lengths `0`, `N - 1`, `N`, and `N + 1` (both in-bounds and extending past the buffer).
- **Never truncate length prefixes with `as u8` or `as u16`, and enforce declared spec/metadata
  maxima.** Every serialized string, column count, row-value length, and token-body length
  (`B_VARCHAR`, `US_VARCHAR`, `USHORT`, `DWORD`, `USHORTCHARBINLEN`) must convert via `try_from` /
  checked arithmetic and enforce the spec's or declared `COLMETADATA`'s maximum width (such as
  8,000 bytes for bounded strings, sharing one constant between metadata and row encoding, and
  `< 0xFFFF` column counts per `MS-TDS 2.2.7.4`) rather than only the integer field's max
  (`u16::MAX`). Public setters — including FFI/binding registry wrappers such as
  `mssql-mock-tds-py` — whose values flow into narrow wire fields must validate those limits
  (returning an explicit error without mutating existing registrations) before mutating state. Ask
  whether a value between the declared metadata limit and the integer type's max, a reserved count
  sentinel (`0xFFFF`), or a supplementary-character string whose `chars().count()` fits, can still
  overflow its UTF-16 code-unit or byte bound when registered through a wrapper, and test `max`
  BMP, `max + 1` BMP, supplementary characters crossing `max`, and reserved count rejection
  verifying non-mutation.
- **Bound every sequential or nested length-prefixed sub-block by its own declared length.**
  Never skip a sub-block's length field with a fixed offset addition and decode from the enclosing
  slice; read the length field and slice the sub-block to `[header..header + declared_len]` with
  checked arithmetic before reading inner fields. Test declared length `0` followed by valid
  trailing bytes, a length shorter than the inner field, and a length extending past the outer
  buffer.
- **Validate peer `ALL_HEADERS` structure, `TYPE_INFO` metadata bounds, identifier limits, discrete
  widths, and the complete parameter/batch tail before dispatch or state mutation.** Request
  parsers must validate enclosed `ALL_HEADERS` sub-header types, lengths, bounds, and required
  entries (MS-TDS 2.2.5.3, reusing `protocol::check_request_body`) rather than only checking
  `TotalLength`, enforce enum/ID ranges and identifier caps (such as `ProcID` `1..=15` and
  `ProcName` `<= 1,046` bytes in MS-TDS 2.2.6.6) before decoding, reject out-of-range type metadata
  (such as bounded UTF-16 `max_len` above 8,000 bytes or odd byte widths, or legacy LOB `max_len`
  above 2 GB) and enforce discrete nullable-type width sets (such as `INTN` widths `{1, 2, 4, 8}`
  with value length `0` for NULL or equal to the declared width, MS-TDS 2.2.5.4.2–2.2.5.4.3)
  rather than checking only `len <= max_len`, and parse through the entire parameter stream and any
  trailing batch/no-exec delimiter (`BatchFlag` `0xFF`, `NoExecFlag` `0xFE`) before executing or
  mutating connection state. Honor or explicitly reject `StatusFlags` (`fByRefValue` `0x01`
  gating `RETURNVALUE`, `fDefaultValue` `0x02`, unnegotiated `fEncrypted` `0x08`). Exclude
  defaulted parameter bytes from raw fallback lookup. Document any procedure-specific use of
  defaulted payloads in `docs/protocols/spec-ambiguities.md`. Validate unused Unicode parameter
  byte lengths and 2-byte alignment without
  UTF-16 `String` decoding (SQL Server preserves unpaired UTF-16 surrogates in user data), and
  model in/out lifecycle side effects (such as releasing a piggybacked input handle before
  preparing its replacement, or mutating tracked transaction/savepoint names) only after checking
  every pre-execution gate — wire validation, `NoExecFlag`, required arity, parameter direction
  (`OUTPUT`), and injected fault/error keys (such as `TM_COMMIT_ERROR_KEY`) — resolving injected
  errors inside the state transition rather than overriding the response after mutating state. Ask whether malformed
  `ALL_HEADERS`, an invalid ID, overlong identifier, invalid declared width, `fByRefValue` (`0` vs
  `1`), `fDefaultValue` (on direct or fallback paths), unpaired surrogate in an unused Unicode
  parameter, malformed trailing parameter, trailing `NoExecFlag`, incomplete arity (`< 3`
  arguments), or an injected error key can bypass validation or corrupt handle/transaction state,
  and test valid boundaries alongside malformed `ALL_HEADERS`, out-of-range
  metadata (with both NULL and short valid payloads), malformed tails after valid leading
  parameters, `fByRefValue` (`0` vs `1`), `fDefaultValue` on both direct and fallback lookup arms,
  unpaired surrogates in unused Unicode parameters, in/out handle replacement (including
  incomplete-arity calls preserving live handles and injected commit errors leaving restart names
  uninstalled), and
  `BatchFlag`/`NoExecFlag` terminators.
- **Thread the completion-token family and failure status through every statement, procedure
  branch, and dispatcher arm.** When a response builder is parameterized by completion token
  (`DONE` for batches vs `DONEINPROC` inside procedures, MS-TDS 2.2.7.6–2.2.7.8), every branch and
  caller arm that closes a statement or procedure — leading errors, terminal errors, and row sets
  alike — must emit that parameter rather than calling a hard-coded `DONE` helper or falling
  through to a batch builder unless a recorded SQL Server trace in
  `docs/protocols/spec-ambiguities.md` proves that divergence, and an enclosing `DONEPROC` must
  carry `DONE_ERROR` when the procedure ended in a terminal error (while staying `0x0000` when a
  succeeding result set followed a non-terminal error). Test each error and result-set combination
  (including first-set terminal errors on both prepare and execute paths) under both batch and
  procedure contexts.
- **Settle a request's state however it ends.** A request ends answered, failed, rejected,
  withdrawn by `EOM | IGNORE`, or cancelled by `ATTENTION` (MS-TDS 2.2.1.7), and an `ATTENTION`
  can come before its response starts, after its first part, or after its end. Whatever the
  request leaves owed is settled on each exit as SQL Server settles it, not dropped (record
  verified server-ordering traps in
  [`docs/protocols/spec-ambiguities.md`](../../docs/protocols/spec-ambiguities.md)). Test that the
  next request still succeeds after each exit.
- **Emit conformant server output by default, in every state.** Unless a test explicitly enables a
  server-side fault-injection knob to exercise client handling of broken or malicious servers,
  every site that writes a packet or frame — responses, acknowledgments, server-initiated close,
  timers, and background tasks included — stays conformant in every session and connection state
  (open, after its own `FIN`, after an error) and under every hold, stall, and delay option: no
  packet longer than the negotiated size (MS-TDS 2.2.3.1.3), nothing after its own `FIN`, and one
  `FIN` per session (MC-SMP 3.1.5.1.1–3.1.5.1.3).
- After prepending or appending response tokens, does the actual buffer's header-inclusive length
  fit the advertised limit, not merely its decoded integer field? Test immediately below, at and
  above that transformed boundary, including an oversized buffer with a wrapped length field;
  rejection must leave the unsent packet unchanged (or re-frame into conformant packets when
  multi-packet framing applies).
- **Tests that expect success prove the client conformed — after detached handlers close.** They
  assert that no violation was recorded (`protocol_violations.is_empty()`), not only that the
  client got its answer, and each binding that exposes mock connection telemetry (such as
  `mssql-mock-tds-py`) exposes the violation list too. Because `run_with_shutdown` joins only the
  accept loop while connection handlers run detached, every test asserting final connection
  telemetry must wait (with a timeout) until every expected connection reports
  `is_transport_closed` (`transport_closed` in bindings) before reading `protocol_violations` or
  final packet/header logs, so late `FIN`/EOF violations cannot escape unread.
- **Publish per-frame telemetry as `O(1)` deltas, and keep incremental stores coherent after a
  mid-connection `clear()` without eager pre-lock copies.** When publishing per-frame telemetry from
  a multiplexing loop to a shared store, append `O(1)` incremental deltas rather than cloning full
  accumulated histories on every frame. Pin that publication with a socket-level test asserting
  immediate EOF or expected response, and that each frame adds only its own entries without
  replacing the stored history, which a reply cannot show. An incremental delta publisher appending
  into a multi-map store while a connection is active can recreate only one map after `clear()` and
  leave joined views empty or out of sync until disconnect overwrites them; conversely, pre-building
  an owned fallback snapshot before awaiting the store lock restores quadratic copying whenever
  another connection or telemetry reader contends on the lock without clearing. If the store is
  cleared while a live connection is active, does the next
  published event borrow the accumulated histories across the lock `.await` and build a full
  snapshot across every joined map only after acquiring the lock and seeing the entry missing?
  Publish on a live connection, test contended publication *without* `clear()` (verifying the
  publish future holds no owned snapshot across the lock `.await`, preserves pre-reserved store
  vector backing pointers on the delta path, and leaves the cursor untouched if cancelled while
  parked), then call `clear()` (both uncontended and under lock contention), send another request
  before disconnecting, assert every store and binding getter observes the active connection
  (`transport_closed == false`) with coherent history and updated request counts, and assert the
  next request resumes `O(1)` incremental updates without duplicating history.
- Known gap: the non-MARS path records no violations yet (#989).

## Combinations, not single knobs

- A new or changed SMP receive rule joins the receive-rule matrix (`tests/raw_peer.rs`): packet
  type × session state × rule, each row asserting the exact frames sent back and the violations
  recorded ([`protocol-to-tests`](../skills/protocol-to-tests/SKILL.md)). A new frame-emitting site
  joins the send-order table across hold, stall, and delay options.
- When adding or changing a configuration knob (delays, close-after, errors, info tokens, TLS,
  redirection, session recovery, or explicit fault injection), test its combinations with other
  knobs acting on the same response path — including the unregistered fallback path. Each row
  asserts both effects, and unsupported combinations fail loudly without mutating state instead of
  silently dropping one effect. For any response-replacing setter, audit every field already
  registered on the same key (columns, rows, info tokens, errors, metadata, following sets,
  trailing info) and test each incompatible field class for rejection. A setter that resets other
  settings documents that behavior, and a test pins it; whenever a knob's default changes, update
  sibling binding docstrings (e.g., `mssql-mock-tds-py`) alongside the crate docs.
- **Wire every public configuration knob end-to-end.** Do not expose a public setter or registry
  control whose stored value is never read by the server's active request handler (including when
  carving a multi-PR change, even when a doc comment scopes it to a future feature not yet landed
  — defer the setter and ahead-of-code doc comments to the PR that implements its handler). Ask
  which active request handler reads each new setter, whether its doc comments match the code at
  this commit, and whether it works on both registered and unregistered requests, and test the
  observable wire response through the server processor alongside sibling knobs (delays,
  close-after, reset ack) rather than only on the registry or token builders in isolation.
- Keep package-facing API descriptions, inventory tables, and limitations in
  [`mssql-mock-tds/README.md`](../../mssql-mock-tds/README.md) and
  [`mssql-mock-tds-py/README.md`](../../mssql-mock-tds-py/README.md) in step with public modules,
  methods, getters, and supported behavior, using absolute links.

## Validation

- `cargo nextest run --frozen -p mssql-mock-tds --all-targets`,
  `cargo nextest run --frozen -p mssql-tds --test test_mock_server --test test_mock_server_tls
  --test test_mock_server_fedauth` (including split `LOGIN7` and challenged `FEDAUTH_TOKEN`),
  and consumer mock-backed unit suites (`cargo nextest run --frozen -p mssqlodbc --lib`,
  `cargo nextest run --frozen -p mssql-rs --lib`, and `mock_tds_server`-backed pytest suites under
  `mssql-py-core/tests/`). The `raw_peer` TLS test needs the test certificates
  (`scripts/generate_mock_tds_server_certs.ps1` or `.sh`).
- `cargo bfmt` and `cargo bclippy` cover only the workspace. Run `.\scripts\bfmt.ps1` and
  `.\scripts\bclippy.ps1` (or the `.sh` scripts) when modifying `mssql-mock-tds-py/`; they also
  check that excluded crate.
