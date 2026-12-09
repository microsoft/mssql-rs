# MARS (Multiple Active Result Sets) Design

Design specification for implementing SQL Server Multiple Active Result Sets (MARS) over `[MC-SMP]` (Session Multiplex Protocol) across `mssql-rs`.

Protocol references: [`docs/protocols/README.md`](./protocols/README.md) (`[MC-SMP]`, `[MS-TDS]`) and [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

---

## 1. Goals, Scope & Non-Goals

### Goals
- Support concurrent active requests and result sets on a single physical SQL Server connection via `[MC-SMP]` 1.0 (`MC-SMP 1.7`, `MS-TDS 1.4`).
- Preserve zero breaking changes for non-MARS connections (`mars_enabled = false`, the default across all crates) and keep their hot path free of measurable overhead. A non-MARS `TdsClient` carries 16 bytes of MARS state (`Option<Arc<MarsConnection>>` and `Option<Box<MarsClientState>>`, both `None`) and the branches that test them. Measured with MARS off over TLS against SQL Server 2025 (`mssql-tds-bench` `query_rows` and `query_prepared`, ABBA with two runs per build), the branch's medians were within +1.0% and −6.1% of `main` (merge-base `9c55621f`) across all 11 benchmarks, inside the 2–5% spread between runs of one build.
- Provide an **Option C public API** (callers hold a single `TdsClient` and open concurrent request handles from `&TdsClient`) backed by an **Option A internal architecture** (shared `Arc<MarsConnection>` multiplexer + one internal session `TdsClient` per command, whose `NetworkTransport` runs over an `[MC-SMP]` session).
- Cache up to **10** idle logical SMP sessions per physical connection (`DEFAULT_MARS_SESSION_CACHE_CAPACITY = 10`, matching `Microsoft.Data.SqlClient`'s `TdsParserSessionPool`), reusing sessions across commands and closing them on disposal.
- Support standard TDS `ENVCHANGE` tokens (`MS-TDS 2.2.7.9`): Database (1), Language (2), CharacterSet (3), SqlCollation (7), standard SQL Server transactions (8, 9, 10, 11, 12, 17), and ResetConnection (18).
- Honor SQL Server's **Batch Execution Environment Copying** and **Synchronous Interleaving & Atomic DDL/DML** semantics without client-side deadlocks or stale cross-batch cache poisoning.
- Support MARS connections in **connection pooling** across `mssql-rs`, `mssql-py-core`, and `mssql-odbc`, strictly separated into distinct pools/partitions from non-MARS connections.
- Support shared explicit transactions, `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN`, idle `SessionRecovery`, `BulkCopy`, and Data-at-Execution (DAE) streamed PLP/TVP parameters over MARS.

### Non-Goals
- **Legacy servers prior to SQL Server 2005 (TDS < 7.2):** SQL Server 7.0 / 2000 (major version < 9 or negotiated TDS < 7.2) are rejected with `Error::ProtocolError` when MARS is requested.
- **Custom or out-of-spec transaction coordinator enlistments:** Only standard SQL Server transaction `ENVCHANGE` handling is supported; non-standard / custom TM enlistments remain rejected.
- **MARS enabled by default:** MARS remains opt-in (`false`) across every crate, matching `msodbcsql` and `Microsoft.Data.SqlClient`.

---

## 7. Slice-by-Slice Implementation Roadmap

| Slice | Scope & Deliverables | Depends On | Primary Validation |
| --- | --- | --- | --- |
| **Slice 0** | Commit `docs/mars-design.md` and `docs/mars-test-plan.md` (with Spec-to-Test Traceability Matrix). | — | Spec coverage review (`MC-SMP` + `MS-TDS`) |
| **Slice 1** | `mssql-tds`: `[MC-SMP]` wire framing (`smp/header.rs`), per-SID ADM & flow control (`smp/session.rs`), `SmpMultiplexer` / `SmpSession` (`smp/multiplexer.rs`), and 3-state full-duplex `SmpDriver` (`smp/driver.rs`). | Slice 0 | `cargo nextest run -p mssql-tds --lib smp` + TDD falsification |
| **Slice 2** | `mssql-mock-tds`: server-side `[MC-SMP]` engine (`smp.rs`), `PRELOGIN` `MARS` toggle, legacy TDS < 7.2 simulation, multi-SID concurrency, fault-injection hooks, and `ConnectionStore::smp_details` (`SmpConnectionDetails`) telemetry. | Slice 0 | `cargo nextest run -p mssql-mock-tds` |
| **Slice 3** | `mssql-tds`: internal session `TdsClient`s over boxed `TransportIo::Smp`, connection-wide `MarsConnection` state, SQL Server 2005 / TDS 7.2+ gate, post-login SMP activation (Mandatory / LoginOnly / TDS 8.0 Strict / NoEncryption / Routing), 10-session `MarsSessionCache`, Option-C `TdsClient`/`TdsRequest` API, `try_revoke_if_idle`, and fail-closed dirty-drop cleanup handoff. | Slices 1, 2 | Mock + live SQL tests, `mssql-tds-bench` non-MARS baseline |
| **Slice 4** | `mssql-tds`: standard `ENVCHANGE` support (Database 1, Language 2, CharacterSet 3 incl. reset restore, SqlCollation 7, standard SQL Server txns 8/9/10/11/12/17, ResetConnection 18; custom TM rejected), `TransactionState` + `txn_barrier`, batch-local `ENVCHANGE` + `env_state_uncertain` re-sync, Batch Execution Environment Copying, Synchronous Interleaving & Atomic DDL/DML, `docs/protocols/spec-ambiguities.md`. | Slice 3 | Unit + mock + live SQL Server integration tests |
| **Slice 5** | `mssql-tds`: `ResetPhase` + `try_prepare_reset_connection` + conservative-dispatch `ResetCarrierGuard`, unsigned monotonic `SESSIONSTATE` ordering + idle `SessionRecovery` with initiator rebinding, `TdsRequest::bulk_copy`, and concurrent DAE streamed PLP/TVP parameters. | Slice 4 | Unit + mock + live SQL Server integration tests |
| **Slice 6** | `mssql-odbc` (`mssqlodbc`): `MARS_Connection=Yes\|No`, symmetric `SQL_COPT_SS_MARS_ENABLED` (`HY011`/`HY092`), `SQL_ACTIVE_STATEMENTS=1`, `LIVE_HANDLES` validation, `WireLease` checkouts with per-`HSTMT` MARS slots, multi-`HSTMT` execution/fetch/DAE/cancel/`SQLEndTran`/`SQL_ATTR_RESET_CONNECTION`, same-connection `secondary_lookup`. | Slice 5 | `cargo nextest -p mssqlodbc`, `cargo miri nextest -p mssqlodbc --profile miri-odbc`, e2e `--compare-with-msodbcsql` |
| **Slice 7** | `mssql-rs`: `Config::mars(bool)`, `&'a Client` lifetime-bound `Request<'a>` (queries, streams, shared transactions), deadpool `TdsManager` pooling (`Reset` calling `try_prepare_reset_connection` & `Ping` calling `try_revoke_if_idle`, separate MARS/non-MARS pools). | Slice 5 | `cargo nextest -p mssql-rs` + `cargo bclippy` |
| **Slice 8** | `mssql-py-core` *(excluded crate)*: `mars_enabled` in `PreparedSqlConnection`/`PoolKey` + `AsyncPoolManager` MARS pooling + `pool/README.md`, multi-cursor sync (`py.detach()` GIL release) & async (`HashMap<CursorId, ActiveOperation>` + `JoinSet` close barrier). | Slice 5 | `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1`, `cargo nextest`, `./dev/test-python.sh` |
| **Slice 9** | `mssql-js`: `JsClientContext.mars_enabled`, NAPI `MarsRequest` + `Connection.create_request(&self)` + close revocation, TypeScript `SqlJsConnection.createRequest()` / `SqlJsRequest`. | Slice 5 | `yarn build && yarn buildapi && yarn test && yarn lint && yarn format:check` |
| **Slice 10** | Hardening: `audit-test-honesty`, `variant-hunting`, finalize `docs/mars-design.md`, `docs/mars-test-plan.md` (100% matrix verified), `docs/protocols/spec-ambiguities.md`, consumer READMEs, full validation matrix. | Slices 6–9 | `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1`, `cargo btest`, all consumer suites |

---

## 8. Pipeline Changes and Justification

The pipeline changes answer three separate questions: does existing behavior still
work with MARS off, does MARS correctly support overlapping requests, and how much
does enabling MARS cost? A smoke run answers the second question for a small set
of workloads; it is not a performance-regression verdict.

### Correctness and Fuzz Coverage

| Change | Why it is needed | Where it runs |
| --- | --- | --- |
| Include `mssql-mock-tds` in explicitly selected nextest archives, test runs, and coverage reports. | The mock implements MARS and is part of the test oracle. Its tests must run even where CI selects packages rather than the whole workspace. | [Native builds](../.pipeline/templates/build-template.yml), [container builds](../.pipeline/scripts/containerized-build.sh) and [tests](../.pipeline/scripts/containerized-test.sh), and [Alpine archives](../scripts/dockerentry/alpine-build.sh). |
| Run Microsoft.Data.SqlClient against the mock's ordinary, typed, error, and MARS responses. | An independent client can catch encoding mistakes that this repository's client and mock might otherwise share. This is interoperability evidence, not a SQL Server performance measurement. | [Linux x64 PR validation](../.pipeline/templates/build-template-container.yml), using a [separate script](../.pipeline/scripts/containerized-sqlclient-reference.sh) and nextest/JUnit profile. Requires .NET 10 and NuGet access; not enabled on ARM64. |

### Performance Measurements and Gates

| Change | Justification | What a successful run means |
| --- | --- | --- |
| Preserve and restore Windows benchmark-driver registrations and verify the DLL selected by each alias. | Avoid measuring an unintended installed driver or overwriting an existing registration permanently. | Registration was verified and cleanup attempted; restoration failures are warnings that need attention. |

### Runtime Limits and Infrastructure Reliability

| Change | Justification and operational cost |
| --- | --- |
| Use `workspace-%8m.profraw` for container coverage. | Merge profiles into an eight-slot pool per instrumented binary instead of creating a large profile file for every test process. |
| Delete completed `target/llvm-cov-target` and `target/miri` builds before Alpine compilation. | Release disk space after their reports are available, without deleting `target/nextest` or all build output. |
| Disable automatic Cargo cache cleanup in [wrapper-launched containers](../.pipeline/scripts/docker-cargo-run.sh). | Old image cache timestamps must not delete host-mounted crates needed by later `--frozen` steps. This affects other pipelines too; agent maintenance must manage cache capacity. |
| Fail when coverage inputs were found but the merge step reported success without completing. | Prevent a success-shaped missing artifact from leaving downstream coverage reporting waiting. The existing no-input warning remains a separate case. |

The storage, cache, and artifact changes are shared pipeline maintenance, not MARS
protocol requirements. Review them with the designated pipeline maintainers.
When evaluating runtime impact, compare the same jobs and execution modes,
separate queueing and retries from execution, and inspect task logs before
attributing a longer run to MARS.

