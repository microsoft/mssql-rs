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
| Live SQL Server integration tests | Shared transactions, interleaved results, batch environments, prepared statements, bulk copy, streamed parameters and cancellation. Record the actual SQL Server version, transport and encryption mode; mock success is not live SQL evidence. | `cargo nextest run -p mssql-tds --test test_mars_live` (shared SQL-auth TCP fixture on every platform) |
| Performance comparison | Distinguish default-path regressions, accidental-MARS overhead and genuine concurrent requests (see section 3). Clippy does not measure overhead. | Run the owning benchmark harness and retain its paired measurements. |
| `mssql-odbc` unit and C++ e2e | Attribute/keyword validation and multiple statements on the in-tree driver. Vendor parity is optional and separate. | `cargo nextest run -p mssqlodbc`; use the regular C++ e2e runner for the host with the in-tree driver. Only use `--compare-with-msodbcsql` on an already provisioned parity host. |
| `mssql-rs` unit, pool & integration | `Config::mars`, `&'a Client` concurrent queries/bulk, deadpool `Reset`/`Ping` revocation & pool separation | `cargo nextest run -p mssql-rs` |
| `mssql-py-core` Rust & Python suites | `PoolKey` partitioning, `AsyncPoolManager` MARS checkout/release, sync/async multi-cursor interleaving, close barriers, GIL release | `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1`, `cargo nextest` in `mssql-py-core/`, `./dev/test-python.sh` |
| `mssql-js` Rust & AVA suites | `JsClientContext.mars_enabled`, concurrent `Promise.all` `SqlJsRequest`, same-request serialization, close revocation | `cd mssql-js && yarn build && yarn buildapi && yarn test && yarn lint && yarn format:check` |
| Full workspace gate | Formatting, clippy (`-D warnings`), workspace coverage tests | `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1`, `cargo btest` |

---

## 2. Spec-to-Test Traceability Matrix

Status column tracks verification (`Planned` -> `Implemented` -> `Verified`). Every normative `[MC-SMP]` and MARS-relevant `[MS-TDS]` section and driver contract must reach `Verified` with an independent-oracle test before completion.

### 2.1 `[MC-SMP]` Wire Format, State Machine & Flow Control

| Spec Section | Requirement | Oracle Kind | Crate & Test Name(s) | Status |
| --- | --- | --- | --- | --- |
| `MC-SMP 2` / `2.2.1` | 16-byte LE header (`SMID=0x53`, `FLAGS`, `SID`, `LENGTH`, `SEQNUM`, `WNDW`) | Fixed-bytes + negative | `mssql-tds`: `smp::header::tests::syn_matches_spec_4_1_bytes`, `rejects_invalid_smid`, `rejects_length_below_header`, `rejects_oversized_frame_length` | Verified |
| `MC-SMP 2.2.1.1` | Single-bit mutually exclusive `FLAGS` (`0x01`, `0x02`, `0x04`, `0x08`); reject combinations | Fixed-bytes + negative | `mssql-tds`: `smp::header::tests::rejects_invalid_and_combined_flags` (`0x00`, `0x03`, `0x06`, `0x0F`, `0xFF`) | Verified |
| `MC-SMP 2.2.2` / `4.1` | `SYN` packet (`LENGTH=16`, `SEQNUM=0`, `WNDW=4`) | Fixed-bytes (Spec §4.1) | `mssql-tds`: `smp::header::tests::syn_matches_spec_4_1_bytes`; `mssql-mock-tds`: `smp::tests::syn_data_fin_roundtrip_and_telemetry` | Verified |
| `MC-SMP 2.2.3` / `4.2` | `ACK` packet (`LENGTH=16`, stable `SEQNUM`, updated `WNDW`) | Fixed-bytes (Spec §4.2) + flow | `mssql-tds`: `smp::header::tests::ack_matches_spec_4_2_bytes`, `smp::driver::tests::delayed_ack_sent_every_two_consumed_packets` | Verified |
| `MC-SMP 2.2.4` / `4.4` | `FIN` packet (`LENGTH=16`, stable `SEQNUM`) | Fixed-bytes (Spec §4.4) | `mssql-tds`: `smp::header::tests::fin_matches_spec_4_4_bytes`; `mssql-mock-tds`: `smp::tests::syn_data_fin_roundtrip_and_telemetry` | Verified |
| `MC-SMP 2.2.5` / `4.3` | `DATA` packet (`LENGTH >= 16`, payload = `LENGTH - 16`, 0-byte & coalesced > 32 KiB) | Fixed-bytes (Spec §4.3) + boundary | `mssql-tds`: `smp::header::tests::data_matches_spec_4_3_bytes`, `smp::driver::tests::zero_byte_data_does_not_eof`, `smp::driver::tests::coalesced_frame_over_32k_streamed_in_bounded_chunks`, `test_mars::mock_mars_split_smp_frames_and_zero_byte_data` | Verified |
| `MC-SMP 3.1.1`–`3.1.3` | Per-SID ADM initialization (`SeqNum=0`, `HighWater=4`, `LastHighWater=4`) & states | Unit state machine | `mssql-tds`: `smp::session::tests::initial_adm_values`, `smp::multiplexer::tests::sid_not_reused_before_peer_fin` | Verified |
| `MC-SMP 3.1.4.2`–`3.1.4.5` | Read/Send/Close/Shutdown, local send quota (`<= 4`), `SendCreditGuard` & `FIN` ordering | Async + fault injection | `mssql-tds`: `smp::driver::tests::send_blocks_at_window_and_wakes_on_ack`, `smp::driver::tests::local_send_quota_bounds_large_peer_wndw`, `smp::driver::tests::enqueue_failure_rolls_back_without_deadlock`, `smp::driver::tests::cancel_while_window_closed_writes_zero_bytes`, `smp::driver::tests::fin_never_overtakes_committed_data`, `smp::driver::tests::shutdown_closes_all_sessions` | Verified |
| `MC-SMP 3.1.5.1`–`3.1.5.1.3` | Receive validation: unknown SID, bad `SEQNUM`, `WNDW` regression, `FinSent` ignores `DATA`, `FinReceived` rejects further packets | Negative + state machine | `mssql-tds`: `smp::session::tests::rejects_out_of_order_data`, `smp::session::tests::rejects_ack_seqnum_mismatch`, `smp::session::tests::rejects_window_regression`, `smp::session::tests::fin_sent_ignores_data_until_peer_fin`, `smp::session::tests::fin_received_rejects_data_ack_fin`, `smp::driver::tests::rejects_unknown_sid` | Verified |
| `MC-SMP 3.1.5.2` & `App. A <3>` | 32-bit wrapping sequence arithmetic, sliding window & delayed ACK (`>= 2`), piggybacked `WNDW`, receive-window growth for fast readers (`MC-SMP 3.1.3.1`) with a shared growth pool | Boundary + flow | `mssql-tds`: `smp::session::tests::seqnum_32bit_wraparound`, `smp::driver::tests::paused_session_does_not_starve_sibling`, `smp::driver::tests::data_piggybacks_wndw_and_elides_redundant_ack`, `smp::session::tests::fast_reader_grows_its_window_and_acks_less_often`, `smp::session::tests::growth_needs_32_mib_per_second_of_payload`, `smp::session::tests::growth_pool_is_conserved_across_sessions`, `smp::session::tests::retrieving_everything_sent_always_leaves_peer_credit`, `smp::driver::tests::fast_reader_advertises_a_grown_window`, `smp::driver::tests::slow_reader_keeps_its_base_window`, `test_mars_live::live_mars_large_reads_grow_per_request_and_keep_growth_per_lease`, `live_mars_interleaved_large_reads_share_window_growth` | Verified (unit + live SQL Server 2017, 2019, 2022, 2025) |
| `MC-SMP 3.1.7` / `3.3.3.1` | Transport disconnect/error wakes all sessions; client rejects server `SYN` | Negative | `mssql-tds`: `smp::driver::tests::client_rejects_server_syn`, `smp::driver::tests::transport_eof_wakes_all_sessions`, `smp::driver::tests::wedged_write_aborts_on_deadline` | Verified |

### 2.2 `[MS-TDS]` MARS Negotiation, Tokens, Lifecycle & Feature Interactions

| Spec Section | Requirement | Oracle Kind | Crate & Test Name(s) | Status |
| --- | --- | --- | --- | --- |
| `MS-TDS 2.2.6.5` / `3.2.5.4`–`3.2.5.10` | `PRELOGIN` `MARS=0x04`, SQL Server 2005 / TDS 7.2+ version gate, post-login SMP activation across Mandatory / LoginOnly / TDS 8.0 Strict / NoEncryption / Named Pipes / Routing redirect | Mock + Live SQL | `mssql-tds`: `test_mars::mock_mars_server_declines_mars_returns_error`, `mock_mars_pre_2005_server_version_rejected`, `mock_mars_pre_tds72_version_rejected`, `mock_mars_concurrent_interleaved_requests`, `test_mars_live::live_mars_concurrent_interleaved_selects_and_large_window` | Verified (mock + live SQL Server 2025 LocalDB Named Pipe/SSPI) |
| `MS-TDS 2.2.5.3.2` / `2.2.6.9` | `ALL_HEADERS` `TransactionDescriptor` & `OutstandingRequestCount`, `txn_barrier` snapshot-to-EOM serialization, shared explicit txns, error 3981 | Unit + Mock + Live SQL | `mssql-tds`: `test_mars::mock_mars_shared_transaction_begin_commit_rollback`, `test_mars_live::live_mars_shared_transaction_visibility_and_error_3981` | Verified (mock + live SQL Server 2025) |
| `MS-TDS 2.2.7.9` | Standard `ENVCHANGE`: Database (1), Language (2), CharacterSet (3, incl. reset restore), SqlCollation (7), Txns (8/9/10/11/12/17), ResetConnection (18); custom/out-of-spec TM rejected | Fixed-bytes + Unit + Live SQL | `mssql-tds`: `envchange_parser::tests::test_parse_transaction_ended_fixed_bytes`, `test_parse_transaction_ended_rejects_nonempty_new_value`, `execution_context::tests::test_character_set_env_change_updates_and_clears`, `test_transaction_ended_env_change_clears_descriptor`, `mars::tests::transaction_state_cas_and_ambiguous_batch_begin` | Verified |
| `MS-TDS 2.2.3.1.2` | `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN` serialization (`ResetPhase`), conservative dispatch boundary, missing-ack kill, cached SMP session survival | Unit + Mock + Live SQL | `mssql-tds`: `mars::tests::reset_carrier_guard_rearms_if_not_dispatched_and_fails_closed_if_dispatched`, `test_mars::mock_mars_reset_connection_quiescence_and_ack`, `mock_mars_reset_connection_missing_ack_fails_closed`, `mock_mars_reset_connection_skip_tran_preserves_transaction`, `mock_mars_reset_connection_gates_sibling_until_ack`, `test_mars_live::live_mars_batch_env_copying_temp_table_error_3997_and_reset_cached_sessions` | Verified (mock + live SQL Server 2025) |
| `MS-TDS 2.2.7.21` | `SESSIONSTATE` unsigned monotonic per-`state_id` ordering (`>= 2^31` gap, `u32::MAX` sticky) & idle MARS `SessionRecovery` with initiator rebinding | Unit + Mock | `mssql-tds`: `session_recovery::tests::process_session_state_ignores_out_of_order_and_uses_unsigned_monotonic_order`, `mars::tests::lifecycle_active_failure_never_enters_broken_idle`, `lifecycle_idle_failure_with_recovery_enters_broken_idle` | Verified (unit) |
| `MS-TDS 2.2.1.7` / `3.2.5.9` | Per-session `ATTENTION` / `EOM\|IGNORE` cancellation & atomic dirty-drop cleanup | Mock + Live SQL | `mssql-tds`: `test_mars::mock_mars_per_sid_cancel_preserves_sibling_requests`, `mock_mars_dirty_drop_autocommit_recovers_via_attention`, `mock_mars_dirty_drop_in_active_transaction_fails_closed`, `mock_mars_fatal_error_severity_20_retires_connection`, `test_mars_live::live_mars_per_sid_cancel_preserves_sibling` | Verified (mock + live SQL Server 2025) |

### 2.3 Behavioral, Pooling, Transport Safety & Consumer Contracts

| Contract | Requirement | Oracle Kind | Crate & Test Name(s) | Status |
| --- | --- | --- | --- | --- |
| **MARS Session Caching** | Cache up to 10 logical SMP sessions; reuse across commands; `FIN` overflow > 10; close sessions holding a grown receive window instead of caching them; clean up on dispose | Mock telemetry + Live SQL | `mssql-tds`: `test_mars::mock_mars_session_cache_25_sequential_reuses_single_syn`, `mock_mars_session_cache_15_concurrent_bounds_at_10_and_fins_5`, `mock_mars_primary_client_backward_compat_and_cache`, `mock_mars_server_fin_after_response_opens_fresh_sid`, `mars::tests::grown_sessions_are_closed_instead_of_cached`, `test_mars_live::live_mars_batch_env_copying_temp_table_error_3997_and_reset_cached_sessions`, `live_mars_large_reads_grow_per_request_and_keep_growth_per_lease` | Verified |
| **Batch Execution Env Copying** | Isolated batch copy (`USE`, language, dateformat, DB, charset, roles); commit on finish; `#temp` shared; error 3997; overlapping-mutation `env_state_uncertain` re-sync | Unit + Live SQL | `mssql-tds`: `mars::tests::shared_env_state_batch_copying_and_overlap_uncertainty`, `test_mars_live::live_mars_batch_env_copying_temp_table_error_3997_and_reset_cached_sessions` | Verified (unit + live SQL Server 2025) |
| **Synchronous Interleaving & Atomic DDL/DML** | Concurrent `SELECT`, `BulkCopy`, DAE streamed PLP; isolated per-SID cancel | Mock + Live SQL | `mssql-tds`: `test_mars::mock_mars_concurrent_interleaved_requests`, `test_mars_live::live_mars_concurrent_interleaved_selects_and_large_window`, `live_mars_bulk_copy_concurrent_with_select`, `live_mars_concurrent_dae_streamed_plp_and_select`, `live_mars_per_sid_cancel_preserves_sibling` | Verified (mock + live SQL Server 2025) |
| **Prepared Statements** | Shared `next_statement_id` & `prepared_handles` across concurrent MARS prepares | Live SQL | `mssql-tds`: `test_mars_live::live_mars_concurrent_prepared_statements` | Verified (live SQL Server 2025) |
| **Transport & Perf Safety** | `SchannelTlsStream` no-flush-during-`Writing`, `current_thread` fairness, driver-published liveness, zero non-MARS size growth | Unit + Clippy | `mssql-tds`: `smp::driver::tests::never_flushes_during_pending_write`, `smp::driver::tests::current_thread_read_write_fairness`, `cargo clippy --frozen` (boxed `SmpTransportIo` & `SslHandler`) | Verified |
| **Connection Pooling Separation** | Separate MARS vs non-MARS pools across all pooled crates; atomic `try_revoke_if_idle` on `Reset` & `Ping` | Unit + Integration | `mssql-tds`: `test_mars::mock_mars_try_revoke_if_idle_rejects_active_and_revokes_idle`; `mssql-rs`: `tests/mars.rs::mars_deadpool_reset_and_ping_recycling`; `mssql-py-core`: `connection_key::tests::mars_enabled_partitions_pool_key_and_false_matches_default`; `mssql-odbc`: `exec_direct::tests::mars_two_statements_execute_fetch_and_reset_concurrently` | Verified (`mssql-tds`, `mssql-rs`, `mssql-odbc`, `mssql-py-core`) |
| **`mssql-odbc` (`msodbcsql` Parity)** | `MARS_Connection=Yes\|No`, symmetric `SQL_COPT_SS_MARS_ENABLED` (`HY011`/`HY092`), `SQL_ACTIVE_STATEMENTS=1` (matching `msodbcsql18 18.07.0001`), multi-`HSTMT` `ConnectionWire`, `secondary_lookup` same-connection routing | Unit + Mock + Live `msodbcsql18` Parity | `mssql-odbc`: `connection_string_parser::tests::mars_connection_is_yes_no`, `set_connect_attr::tests::mars_enabled_accepts_only_on_and_off`, `handles::wire::tests::leasing_keeps_the_client_allocation_in_place`, `exec_direct::tests::mars_two_statements_execute_fetch_and_reset_concurrently`, plus direct live side-by-side parity run vs retail `msodbcsql18` (`SQL_DRIVER_VER=18.07.0001`) on SQL Server 2025 LocalDB | Verified (unit/mock + live `msodbcsql18 18.07.0001` parity) |
| **`mssql-rs`** | `Config::mars(bool)`, lifetime-bound `&'a Client` concurrent `Request<'a>`, deadpool `Reset`/`Ping` | Unit + Mock | `mssql-rs`: `tests/mars.rs::mars_concurrent_interleaved_streams_and_shared_transaction`, `mars_deadpool_reset_and_ping_recycling` (163/163 tests) | Verified |
| **`mssql-py-core`** | Sync & async multi-cursor MARS, GIL release, `JoinSet` close barrier, `PoolKey` + `AsyncPoolManager` | Clippy + Rust/PyO3 unit & mock | `mssql-py-core`: `connection_key::tests::mars_enabled_partitions_pool_key_and_false_matches_default`, `async_session::tests::mars_allows_concurrent_distinct_cursor_claims_while_serializing_same_cursor`, `async_handle::tests::mars_logical_connection_concurrent_cursors_and_close_barrier` | Verified (Rust/PyO3 + mock); Live pytest pending SQL Server |
| **`mssql-js`** | Negotiated mode, distinct NAPI requests and the ordinary `Request` API | Rust + AVA unit and integration | `context::tests::msf_and_mars_preserve_explicit_and_default_options`; `__test__/unittests/mars.spec.mjs`; `__test__/integration/query/result_set.spec.mjs` (`--match='*MARS*'`) | Two AVA unit cases and three real-addon cases against the TCP/TLS mock passed. Separate live SQL run outstanding. |

## 3. Coverage by owning suite

The table above records protocol contracts. The inventory below tracks a different question: does the mode reach the actual consumer and its runner? A Cargo workspace run does not run AVA, pytest, C++ e2e or either cargo-fuzz workspace. A mock pass is not live SQL or performance evidence.

The required matrix uses the in-tree driver with the portable mock or a configured TCP SQL Server. No Windows-specific driver installation, LocalDB instance, registry entry for a Microsoft reference driver, or named-pipe transport is required. ODBC tests use the in-tree driver through the host Driver Manager; reference-driver parity is a separate, optional run on a provisioned host. Historical platform-specific observations do not verify other platforms.

| Owning suite | Required observation |
|---|---|
| `mssql-tds` inline SMP tests, `mssql-mock-tds` and `mssql-tds/tests/test_mars.rs` | Fixed protocol bytes, two independent sets of rows, session reuse/close observed by the mock. |
| `mssql-tds/tests/test_mars_live.rs` and `mssql-rs/tests` | Live server semantics, plus high-level request lifetime, streaming, transactions and pool recycling. Distinguish the high-level mock cases from live SQL. |
| `mssql-odbc/src`, `mssql-odbc/tests/e2e/tests` and its `multithreaded_tests` | `AttributesTest.MarsConnectionKeywordIsReadable` and `SharedMarsConnectionLiveTest.ClosingOneStatementPreservesItsSibling`. Use the in-tree ODBC driver; retain non-MARS busy cases. Record version and platform for any optional reference comparison. |
| `mssql-py-core/src`, `mssql-py-core/tests` | `pytest tests/test_cursor.py tests/test_async_cursor.py tests/rs-only-tests/test_mock_mars.py -k mars` exercises public cursors using mock/live fixtures and checks distinct mock session IDs. `pool_sql::live_mars_pool_reuses_a_quiescent_physical_connection` checks private pool checkout with the configured server. `tests/mssql_python` depends on the external wrapper's option mapping; private pool code is not a public Python pool. |
| `mssql-js/__test__/unittests` and `__test__/integration` | Unit tests isolate routing. A real-addon/server case must still prove two independent requests and the same ordinary query in both modes. A batch with two result sets does not prove MARS. |
| `mssql-tds/fuzz` and `mssql-odbc/fuzz` | `fuzz_mars_sessions` (TDS); `fuzz_mars_keyword` and `fuzz_mars_statements` (ODBC). Record seed/path evidence for SMP sessions and ODBC statement handling. Listing/building a target or fuzzing only a keyword is insufficient. |
| `mssql-tds/benches/perf.rs`, `mssql-tds-bench/benches`, `mssql-rs/benches`, `mssql-odbc-bench`, `mssql-py-core/benchmarks`, `mssql-js/perf` | Every existing connection-bearing workload gets the paired comparison below. No separate root-only benchmark. |
| Other directories | The CLI/`sqlcmd` have no public MARS option in this revision. Compile-only conversion fixtures, packaging/locale tests and certificate assets have no negotiated transport. Python smoke tests for private-link authentication do not prove MARS. `mssql-mock-tds-py` supplies test fixtures rather than a client API. Offline decimal and token microbenchmarks remain mode-independent controls. |

### Accidental MARS is a same-build comparison

| Comparison | What changes | What it answers |
|---|---|---|
| Pinned/pre-change OFF vs candidate OFF | Driver revision only | Did ordinary users regress without enabling MARS? |
| Candidate OFF vs candidate ON, **one active request per connection** | Negotiated mode only | What does enabling MARS cost when the application does not multiplex? |
| Candidate ON, **two or more active requests on one physical connection** | Schedule of a separately named workload | How does genuine MARS perform? Multiple physical connects, even simultaneous ones, are not this case. |

Keep the SQL, data shape, fetch/batch size, TLS, packet size, timing boundary and expected work identical across each pair. Assert mode and result correctness; a skipped case or a missing partner is not a zero delta. Keep cold connection cost separate from steady-state fetch. Alternate measurement order on the same host, retain raw samples and report latency/throughput with units, workload ID, revision, driver/server versions and OS.

Use focused functional tests and seed/pair smoke runs on PRs. Use scheduled fuzzing and dedicated Linux/Windows performance jobs for full results. In the native TDS/ODBC labs, flag an elapsed-time increase over 5% only if it reproduces in at least 3 of 4 confirmation pairs (exclude the screening sample). Follow the [TDS runbook](../mssql-tds-bench/perf-lab/MONITORING.md) for cross-run confirmation. Binding results are informational until repeatable. Record **not measured**, **inconclusive**, **confirmed regression**, or **no confirmed regression above threshold**, per workload. The inventory itself makes no performance claim.

### Running the binding comparisons

Build the JS addon and TypeScript API (`yarn build`, `yarn buildapi` in `mssql-js`) and install the in-tree Python binding in a virtual environment with its test dependencies. From the repository root, with Cargo and Node on `PATH`:

```text
python scripts/run_mars_binding_benchmarks.py --fixture mock --smoke --out target/mars-bindings-smoke
python scripts/run_mars_binding_benchmarks.py --out target/mars-bindings-sql
```

The first command also needs the in-tree `mssql-mock-tds-py` binding and the [mock TLS fixture](../mssql-tds/tests/test_certificates/README.md). It starts an ephemeral server, checks mode and distinct session IDs for each binding, and emits **no timing verdict**. The second requires a disposable TCP SQL Server (`DB_HOST`, `DB_PORT`, `DB_USERNAME`, `SQL_PASSWORD` and the certificate settings). It records the server version, release workload samples, and adjacent OFF/ON then ON/OFF pairs. Use a fresh `--out` directory per run. `summary.json` is complete only after every requested workload and its separate overlap case pass.

### Execution evidence and remaining gaps

- **Functional (Windows):** 23/23 TDS and high-level Rust mock tests, 3/3 in-tree ODBC MARS cases, 6/6 public pytest cases, and 3/3 server-backed AVA cases passed. The AVA run independently observed 0, 1 and 2 distinct SIDs for OFF, ordinary ON and overlapping ON. The two C++ e2e selectors built; the Windows Driver Manager rejected an unregistered DLL path (`IM002`), so that run is not counted. No driver was installed.
- **Generated coverage:** Both fuzz workspaces passed 8 retained seeds and 640 deterministic generated cases. On Windows x64, three separate coverage-guided libFuzzer campaigns then completed 256 executions each (768 total) with nonzero coverage and no oracle failures. These were conformance runs without a memory sanitizer. The Linux PR container replays the seeds; the scheduled fuzz stage runs all three targets with their retained corpora. See the [conformance guide](../mssql-tds/fuzz/README-COVERAGE.md#mars-conformance).
- **Ordinary and overlapping workloads:** The loopback native collector produced matched `connect_only` and `connect_close` samples and separate cold/warm overlap samples; its mock saw 134 physical connections with two distinct SIDs. The binding smoke exercised all three 100k-row Rust cases, Python `fetchone` and `fetchmany`, and the four-row JS connect/query/close case OFF and ON; each binding also exercised two simultaneous streams. The Rust overlap drained two 50k-row results. Mock rows verify work and routing, not database performance.
- **ODBC and CI:** The compiled catalog lists 29 ordinary workloads in 13 scenarios and one ON-only overlap case. All 26 [ODBC comparator tests](../mssql-odbc-bench/README.md#comparator-tests) passed, including the official comparator and PR smoke checks. All 87 benchmark-pipeline tests passed, including dispatch and fuzz registration. PR CI selects short binding/ODBC runs; full native labs are scheduled on Linux and Windows. The pre-MARS ODBC baseline uses `legacy-default`; a preprovisioned vendor comparison is optional. No hosted run was queued as part of this verification.
- **Live performance:** The [LocalDB pilot](#live-sql-server-localdb-pilot) found no slowdown on three ordinary Rust row workloads. Encrypted TCP, other bindings and dedicated per-platform lab results remain unmeasured.

### Live SQL Server LocalDB pilot

The high-level Rust `row_streaming` release benchmark ran against SQL Server 2025 Express LocalDB **17.0.4025.3**, not the mock. The server reported a local named pipe, NTLM and no transport encryption in both modes. Each workload used one active request per connection and checked that it returned 100,000 rows. The timed operation excluded login and table setup.

| Workload | MARS OFF (ms) | MARS ON (ms) | Paired elapsed-time change | Pairs over 5% slower |
|---|---:|---:|---:|---:|
| Stream rows as they arrive | 52.53 | 46.23 | −12.6% | 0/4 |
| Buffer the result | 72.65 | 60.68 | −16.0% | 0/4 |
| Buffer, then iterate as a stream | 80.99 | 71.71 | −11.7% | 0/4 |

One screening pair was excluded. The four confirmation pairs ran ON/OFF, OFF/ON, OFF/ON, ON/OFF; each mode collected 20 Criterion samples per workload. The time columns are medians of the four per-mode medians. The percentage is the median of the four within-pair changes, not a ratio of the two summary columns. MARS ON was faster in every confirmation pair on this host. This is not a general speedup claim or an encrypted-TCP regression verdict.

The run used one binary from the working tree at `b0b7da1bd222` (SHA-256 `82cd4df7d1385ea1dfdc192759f15482ed7e805350e96bd20da0444242221d6e`), built with Rust 1.99.1 on Windows x64. No ODBC driver was used. The temporary server instance was removed; the local summary and raw samples are under `target/mars-localdb-28190185-0218/`.
