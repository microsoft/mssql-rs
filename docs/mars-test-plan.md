# MARS Test Plan & Spec-to-Test Traceability Matrix

Verification plan for MARS (`[MC-SMP]` + `[MS-TDS]`) across `mssql-tds`, `mssql-mock-tds`, `mssql-odbc`, `mssql-rs`, `mssql-py-core`, and `mssql-js`.

Companion design document: [`docs/mars-design.md`](./mars-design.md).
Protocol references: [`docs/protocols/README.md`](./protocols/README.md), [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

---

## 1. Test Layers & Validation Commands

| Layer | Purpose | Runner / Command |
| --- | --- | --- |
| Wire & state-machine unit tests | Independent-oracle fixed-bytes, round-trip, boundary, wraparound, negative, and linearization tests | `cargo nextest run -p mssql-tds --lib smp` / `mars` / `envchange` / `session_recovery` |
| Mock server protocol & fault-injection tests | Deterministic multi-SID interleaving, 10-session cache telemetry, window stalls, split/coalesced/empty/oversized `DATA`, dirty-drop matrix, `RESETCONNECTION` & `SessionRecovery` races, legacy TDS < 7.2 rejection | `cargo nextest run -p mssql-mock-tds` and `cargo nextest run -p mssql-tds --test ...` |
| Full workspace gate | Formatting, clippy (`-D warnings`), workspace coverage tests | `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1`, `cargo btest` |

---

## 2. Spec-to-Test Traceability Matrix

Status column tracks verification (`Planned` -> `Implemented` -> `Verified`). Every normative `[MC-SMP]` and MARS-relevant `[MS-TDS]` section and driver contract must reach `Verified` with an independent-oracle test before completion.

### 2.1 `[MC-SMP]` Wire Format, State Machine & Flow Control

| Spec Section | Requirement | Oracle Kind | Crate & Test Name(s) | Status |
| --- | --- | --- | --- | --- |
| `MC-SMP 2` / `2.2.1` | 16-byte LE header (`SMID=0x53`, `FLAGS`, `SID`, `LENGTH`, `SEQNUM`, `WNDW`) | Fixed-bytes + negative | `mssql-tds`: `smp::header::tests::syn_matches_spec_4_1_bytes`, `rejects_invalid_smid`, `rejects_length_below_header`, `rejects_oversized_frame_length` | Verified |
| `MC-SMP 2.1` | Frames per write: queued frames share a write over TCP; over TLS records and named-pipe messages, which SQL Server parses alone, every frame is written alone | Write counts + message-type pipe server | `mssql-tds`: `smp::driver::tests::queued_frames_share_one_write_and_one_flush`, `smp::driver::tests::tls_streams_never_share_a_write_between_frames`, `smp::driver::tests::tls_shutdown_writes_each_fin_alone`, `smp::driver::tests::named_pipes_never_share_a_message_between_frames` | Verified |
| `MC-SMP 2.2.1.1` | Single-bit mutually exclusive `FLAGS` (`0x01`, `0x02`, `0x04`, `0x08`); reject combinations | Fixed-bytes + negative | `mssql-tds`: `smp::header::tests::rejects_invalid_and_combined_flags` (`0x00`, `0x03`, `0x06`, `0x0F`, `0xFF`) | Verified |
| `MC-SMP 2.2.2` / `4.1` | `SYN` packet (`LENGTH=16`, `SEQNUM=0`, `WNDW=4`) | Fixed-bytes (Spec §4.1) | `mssql-tds`: `smp::header::tests::syn_matches_spec_4_1_bytes`; `mssql-mock-tds`: `smp::tests::syn_establishes_session_and_fin_handshake_recycles_sid`, `smp::tests::telemetry_records_packets_windows_and_acks` | Verified |
| `MC-SMP 2.2.3` / `4.2` | `ACK` packet (`LENGTH=16`, stable `SEQNUM`, updated `WNDW`) | Fixed-bytes (Spec §4.2) + flow | `mssql-tds`: `smp::header::tests::ack_matches_spec_4_2_bytes`, `smp::driver::tests::delayed_ack_sent_every_two_consumed_packets` | Verified |
| `MC-SMP 2.2.4` / `4.4` | `FIN` packet (`LENGTH=16`, stable `SEQNUM`) | Fixed-bytes (Spec §4.4) | `mssql-tds`: `smp::header::tests::fin_matches_spec_4_4_bytes`; `mssql-mock-tds`: `smp::tests::syn_establishes_session_and_fin_handshake_recycles_sid` | Verified |
| `MC-SMP 3.1.1`–`3.1.3` | Per-SID ADM initialization (`SeqNum=0`, `HighWater=4`, `LastHighWater=4`) & states | Unit state machine | `mssql-tds`: `smp::session::tests::initial_adm_values`, `smp::driver::tests::fin_never_overtakes_committed_data_and_sid_not_reused_before_peer_fin` | Verified |
| `MC-SMP 3.1.4.2`–`3.1.4.5` | Read/Send/Close/Shutdown, local send quota (`<= 4`), `SendCreditGuard` & `FIN` ordering, nothing sent once aborted, cancelled, late or after the peer's `FIN` | Async + fault injection | `mssql-tds`: `smp::driver::tests::send_blocks_at_window_and_wakes_on_ack_and_cancel_writes_zero_bytes`, `smp::driver::tests::local_send_quota_bounds_large_peer_wndw`, `smp::driver::tests::abort_and_enqueue_failure_rolls_back_without_deadlock`, `smp::driver::tests::a_send_after_abort_fails_before_reserving_credit`, `smp::driver::tests::a_send_on_a_session_the_peer_closed_fails_at_once`, `smp::driver::tests::a_send_cancelled_or_late_before_it_starts_writes_nothing`, `smp::driver::tests::a_cancel_landing_during_an_inline_write_wins`, `smp::session::tests::a_frame_reserved_before_the_peer_fin_is_not_stamped_after_it`, `smp::session::tests::no_ack_is_stamped_after_the_peer_fin`, `smp::driver::tests::fin_never_overtakes_committed_data_and_sid_not_reused_before_peer_fin`, `smp::driver::tests::shutdown_closes_all_sessions_and_try_recv_data_skips_empty` | Verified |
| `MC-SMP 3.1.5.1`–`3.1.5.1.3` | Receive validation of every packet type against SID, `SEQNUM`, `WNDW`, `LENGTH`, `FLAGS` and session state: unknown SID, bad `SEQNUM`, `WNDW` regression, a `SEQNUM` past the receive window in any state, `FinSent` ignores `DATA` but still tracks its `SEQNUM` and `WNDW`, `FinReceived` rejects further packets | Negative + state machine | `mssql-tds`: `smp::driver::tests::server_frames_follow_every_mc_smp_receive_rule`, `smp::session::tests::rejects_out_of_order_data`, `smp::session::tests::rejects_ack_seqnum_mismatch`, `smp::session::tests::rejects_window_regression`, `smp::session::tests::a_fin_is_checked_against_the_receive_window_across_the_wrap`, `smp::session::tests::fin_sent_ignores_data_until_peer_fin`, `smp::session::tests::fin_received_rejects_data_ack_fin`, `smp::driver::tests::client_rejects_server_syn_and_unknown_sid` | Verified |
| `MC-SMP 3.1.7` / `3.3.3.1` | Transport disconnect/error wakes all sessions and runs the failure hook once, also one registered after the failure; client rejects server `SYN` | Negative | `mssql-tds`: `smp::driver::tests::client_rejects_server_syn_and_unknown_sid`, `smp::driver::tests::transport_eof_fires_failure_hook_and_wakes_all_sessions`, `smp::driver::tests::a_failure_hook_registered_after_the_failure_runs_once`, `smp::driver::tests::a_failure_hook_registered_right_after_start_never_misses_an_immediate_eof`, `smp::driver::tests::wedged_write_aborts_on_deadline` | Verified |

### 2.3 Behavioral, Pooling, Transport Safety & Consumer Contracts

| Contract | Requirement | Oracle Kind | Crate & Test Name(s) | Status |
| --- | --- | --- | --- | --- |
| **Transport & Perf Safety** | `SchannelTlsStream` no-flush-during-`Writing`, `current_thread` fairness, per-poll budgets (arrived frames of every kind, empty `DATA` a reader skips, an inline read or catch-up out of budget), driver-published liveness, zero non-MARS size growth | Unit + Clippy | `mssql-tds`: `smp::driver::tests::never_flushes_during_pending_write`, `smp::driver::tests::current_thread_read_write_fairness`, `smp::driver::tests::arrived_frames_yield_after_the_per_poll_budget`, `smp::driver::tests::a_burst_of_queued_empty_frames_is_skipped_a_budget_per_poll`, `smp::driver::tests::a_payload_behind_a_budget_of_empty_frames_is_returned_in_the_same_poll`, `smp::driver::tests::the_session_end_behind_queued_empty_frames_is_reported_after_them`, `smp::driver::tests::the_budget_spans_queued_empty_frames_and_frames_read_inline`, `smp::driver::tests::an_inline_reader_out_of_budget_as_its_buffer_empties_wakes_itself`, `smp::driver::tests::a_catch_up_out_of_budget_as_its_buffer_empties_wakes_the_driver`, `network_transport::tests::a_tds_packet_split_around_a_burst_of_empty_smp_frames_is_read_a_budget_per_poll`, `cargo clippy --frozen` (boxed `SmpTransportIo` & `SslHandler`) | Verified |
