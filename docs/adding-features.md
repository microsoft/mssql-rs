# Adding Features to `mssql-rs`

Guide for engineers and coding agents adding features across the `mssql-rs` repository. Pairs the
repository layout with its protocol layering, crate boundaries, skills, and validation gates.

Start here alongside [`.github/copilot-instructions.md`](../.github/copilot-instructions.md) and
the crate-specific files in [`.github/instructions/`](../.github/instructions/).

---

## 1. Repository & Crate Map

Rust toolchain is pinned in [`rust-toolchain.toml`](../rust-toolchain.toml); crate Rust editions
live in each `Cargo.toml`, and [`clippy.toml`](../clippy.toml) enables `check-private-items = true`.

| Directory | Cargo package (`-p`) | Workspace | Role & key boundary |
|---|---|---|---|
| `mssql-tds/` | `mssql-tds` | Member | Core async TDS protocol client (published to crates.io) |
| `mssql-rs/` | `mssql-rs` | Member | High-level Tiberius-style Rust driver + deadpool over `mssql-tds`; strict panic-free clippy lints in `mssql-rs/Cargo.toml` |
| `mssql-odbc/` | **`mssqlodbc`** | Member | ODBC 3.x C-API driver (`cdylib` + `rlib`); contract is `msodbcsql` parity |
| `mssql-js/` | `mssql-js` | Member | NAPI-RS `cdylib` (`src/`) + TypeScript wrapper (`lib/` → `dist/`); Yarn pinned by `packageManager` in `mssql-js/package.json` |
| `mssql-sqlcmd/` | `mssql-sqlcmd` | Member | C-ABI `staticlib` for native `sqlcmd` (JSON output, `diagnose`, localization, telemetry); 64-bit-only `mssql-tds` dep (`win-x86` omits `diagnose`) |
| `mssql-mock-tds/` | `mssql-mock-tds` | Member | Mock TDS server library + CLI for deterministic offline/wire tests |
| `mssql-tds-cli/` | `mssql-tds-cli` | Member | Interactive T-SQL CLI demo over `mssql-tds` |
| `mssql-tds-bench/` | `mssql-tds-bench` | Member | Fixed Criterion benchmark harness over `mssql-tds` (`features = ["test-util"]`) |
| `mssql-py-core/` | `mssql-py-core` | **Excluded** | PyO3 `abi3` native runtime (`mssql-python-rs`, ABI pinned in `mssql-py-core/Cargo.toml`) for `mssql-python`; sync + shared-Tokio async cursors, bulk copy, Arrow |
| `mssql-mock-tds-py/` | `mssql-mock-tds-py` | **Excluded** | PyO3 `abi3` bindings to `mssql-mock-tds` (ABI pinned in `mssql-mock-tds-py/Cargo.toml`) |

Supporting non-Cargo directories:
- `mssql-odbc-bench/` — C++ benchmark harness comparing ODBC drivers via the Driver Manager.
- `docs/` — cross-crate design docs, plans, release guides, and [`docs/protocols/`](./protocols/README.md).
- `scripts/` — cross-workspace check/build/release helpers (`bfmt.*`, `bclippy.*` include the excluded `mssql-py-core`; `mssql-mock-tds-py` is also excluded from the workspace and checked separately).
- `dev/` — local dev helpers (`dev-launchsql.sh`, `devtests.*`, `test-python.sh`, `hooks/`).
- `kerberos-test/`, `containers/`, `conf/` — Docker Kerberos/SQL test fixtures.
- `.pipeline/` & `.github/workflows/` — Azure DevOps validation/release pipelines and GitHub PR checks.

---

## 2. Architecture & Protocol Layering

All wire protocol, TLS, authentication, token parsing, and data-type framing live **once** in
`mssql-tds`. Consumer crates expose ecosystem-native APIs and FFI surfaces without reimplementing
TDS.

```mermaid
flowchart TB
    subgraph Consumers["Consumer Crates (FFI / High-Level APIs)"]
        RS["mssql-rs<br/>(Tiberius-style Rust)"]
        ODBC["mssql-odbc (mssqlodbc)<br/>(ODBC 3.x C ABI)"]
        PY["mssql-py-core<br/>(PyO3, excluded from workspace)"]
        JS["mssql-js<br/>(NAPI-RS + TypeScript)"]
        CMD["mssql-sqlcmd<br/>(sqlcmd C ABI, 64-bit diagnose)"]
    end

    subgraph Core["mssql-tds (Strict Layering)"]
        CLIENT["Connection & Client API<br/>connection/, connection_provider/, handler/, cursor/, query/, security/"]
        MSG["Messages & Features<br/>message/, message/features/, datatypes/"]
        TOK["Token Stream & Parsers<br/>token/, token/parsers/, io/token_stream.rs"]
        IO["Packet I/O & Framing<br/>io/packet_reader.rs, packet_writer.rs, reader_writer.rs"]
        XPORT["Transport & TLS<br/>connection/transport/ (TCP, Named Pipes, LocalDB, TLS/Schannel/Network.framework)"]
        CLIENT --> MSG --> TOK --> IO --> XPORT
    end

    MOCK["mssql-mock-tds / mssql-mock-tds-py<br/>(Mock TDS Server for Tests)"]

    RS --> CLIENT
    ODBC --> CLIENT
    PY --> CLIENT
    JS --> CLIENT
    CMD -. "64-bit only" .-> CLIENT
    XPORT -. "test wire" .- MOCK
```

### `mssql-tds/src/` Module Map

| Layer / Concern | Paths | Responsibility |
|---|---|---|
| Transport & TLS | `connection/transport/` (`any_transport`, `network_transport`, `named_pipes`, `localdb`, `parallel_connect`, `tls/`, `win_tls/`, `ssl_handler`, `certificate_validator`) | Socket/pipe I/O, TDS 7.4/8.0 TLS handshakes, certificate validation |
| Packet I/O | `io/` (`packet_reader`, `packet_writer`, `reader_writer`, `token_stream`) | TDS packet headers, payload framing/overflow flush, token-stream adapter |
| Tokens | `token/` (`tokens.rs`, `tokenitems.rs`, `parsers/*_parser.rs`) | One parser module per TDS token (`COLMETADATA`, `ROW`, `NBCROW`, `DONE*`, `ENVCHANGE`, `ERROR`, `INFO`, `FEATUREEXTACK`, `SESSIONSTATE`, `FEDAUTHINFO`, etc.) |
| Messages & Features | `message/` (`prelogin`, `login`, `login_options`, `batch`, `rpc`, `bulk_load`, `attention`, `transaction_management`, `headers`, `parameters/`, `features/`) | Client request serialization and `LOGIN7` FeatureExt negotiation (`always_encrypted`, `fedauth`, `jsonfeature`, `vectorfeature`, `session_recovery`, `useragent`, `utf8`, etc.) |
| Data Types | `datatypes/` (`sqldatatypes`, `sqltypes`, `column_values`, `decoder`, `sync_decoder`, `encoder`, `tds_value_serializer`, `row_writer`, `bulk_copy_metadata`, `sql_*`) | Wire type metadata, row/value decode & encode, zero-copy `RowWriter` delivery, bulk-copy metadata |
| Client & Session | `connection/` (`client_context`, `tds_client.rs`, `tds_client/`, `execution_context`, `session_recovery`, `bulk_copy`, `cursor_ops`, `datasource_parser`, `multi_subnet_failover`, `dns_cache`, `instance_cache`), `connection_provider/`, `handler/` | Connection establishment (`HandlerFactory`), request lifecycle, transactions, recovery, bulk copy, server cursors |
| Security | `security/` (`crypto/`, `encryption/`, `keystore/`, `unix/`, `windows/`, `cell_decryptor`, `describe_parameter_encryption`, `spn`) | Always Encrypted, SSPI (Windows), GSSAPI/Kerberos (Unix) |
| Errors & Core | `core.rs`, `error/` | `TdsResult<T>`, `thiserror` error variants, shared enums (`EncryptionSetting`, etc.) |

---

## 3. Feature Implementation Playbooks

### A. Adding a TDS / SMP Wire Capability (Message, Framing, FeatureExt, or Token)

1. **Check specs & ledger:** Read `[MS-TDS]` / `[MC-SMP]` via `docs/protocols/.local/` (if present)
   or [`docs/protocols/README.md`](./protocols/README.md), and grep
   [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md) for the section number.
2. **Design gate:** For non-trivial framing, state machines, or async/cancellation changes, run
   [`plan-then-rubber-duck`](../.github/skills/plan-then-rubber-duck/SKILL.md).
3. **Implement cleanly along `mssql-tds` layers (do not skip layers):**
   - Negotiated feature extension → add under `mssql-tds/src/message/features/` and register in
     `message/login.rs` + `handler/handler_factory.rs` (`SessionSettings` / `NegotiatedSettings`).
   - New packet/framing rule → `mssql-tds/src/io/` and `connection/transport/`.
   - New token → `mssql-tds/src/token/tokens.rs` + dedicated `mssql-tds/src/token/parsers/<token>_parser.rs`
     + wire into `io/token_stream.rs`.
   - New client operation → `mssql-tds/src/message/` + `mssql-tds/src/connection/tds_client.rs` (or
     submodule under `connection/tds_client/`).
4. **Update `mssql-mock-tds`** (`protocol.rs`, `server.rs`, `query_response.rs`) when tests need
   deterministic mock server support for the new handshake/token/framing.
5. **Drive test-first & falsify:** Follow [`tdd-protocol-slice`](../.github/skills/tdd-protocol-slice/SKILL.md)
   and [`protocol-to-tests`](../.github/skills/protocol-to-tests/SKILL.md) — pair fixed-bytes tests
   with round-trips, negative/boundary cases, and live SQL Server integration tests under
   `mssql-tds/tests/`.

### B. Adding a Connection Option / Configuration Knob

A knob present in `mssql-tds` is not user-reachable until wired through each target consumer:

1. **Core (`mssql-tds`):**
   - Add field and sensible default to `ClientContext` (`mssql-tds/src/connection/client_context.rs`);
     box large non-primitive fields to keep async state small.
   - Thread into `HandlerFactory` (`handler/handler_factory.rs`), `Prelogin` / `Login`, and
     `RecoveryContext` (`connection/session_recovery.rs`) if reconnection must enforce parity.
2. **Rust driver (`mssql-rs`):** Add fluent builder method on `Config` (`mssql-rs/src/config.rs`),
   redact sensitive fields in `Debug`, and wire into `Client::connect` / `TdsManager`.
3. **ODBC (`mssql-odbc`):**
   - Parse keyword in `connection/connection_string_parser.rs` (move out of `KNOWN_IGNORED_KEYS` if
     previously ignored).
   - If exposed via `SQLSetConnectAttr` / `SQLGetConnectAttr`, update `api/attributes.rs`,
     `api/set_connect_attr.rs`, and `api/get_connect_attr.rs` symmetrically (never `SQL_SUCCESS` on
     set with `HY092` on get). Verify parity against `msodbcsql`.
4. **Python (`mssql-py-core`):** Extract from connection dict in `src/connection.rs` (and async
   equivalent), and include in `src/connection_key/` if it affects connection/pool identity.
5. **Node.js (`mssql-js`):** Expose in `src/context.rs` / `src/connection.rs` and `lib/connection.ts`.

### C. Adding a SQL Data Type or Conversion

1. **`mssql-tds/src/datatypes/`:** Update `sqldatatypes.rs`, `sqltypes.rs`, `column_values.rs`,
   `decoder.rs` / `sync_decoder.rs`, `tds_value_serializer.rs`, `row_writer.rs`, and
   `bulk_copy_metadata.rs` (if bulk-copyable). Add type module `sql_<type>.rs` if complex.
2. **`mssql-rs/src/`:** Update `column.rs`, `row.rs`, `compat/conversion.rs`, `query.rs`,
   `prepared.rs`, `bulk.rs` / `bulk_arrow.rs` (preserving fallible `Result` conversions).
3. **`mssql-odbc/src/`:** Update `api/odbc_types.rs`, `params/conversion_matrix.rs`,
   `conversion/fetch_convert.rs`, `conversion/param_convert.rs`, and metadata APIs
   (`describe_col.rs`, `describe_param.rs`, `col_attribute.rs`, `get_type_info.rs`, `get_data.rs`,
   `bind_param.rs`).
4. **`mssql-py-core/src/`:** Update `types.rs`, `row_writer.rs`, `async_parameters.rs`,
   `async_description.rs`, `bulkcopy.rs`, and `arrow_bulkcopy.rs`.
5. **`mssql-js/`:** Update `src/ffidatatypes.rs`, `src/binary_row_writer.rs`, `src/datatypes/`, and
   `lib/datatypes/`.

### D. Consumer-Specific Requirements

Always read the matching `.github/instructions/*.instructions.md` before editing a crate:

- **`mssql-tds/`** → [`.github/instructions/mssql-tds.instructions.md`](../.github/instructions/mssql-tds.instructions.md)
- **`mssql-rs/`** → [`.github/instructions/mssql-rs.instructions.md`](../.github/instructions/mssql-rs.instructions.md)
- **`mssql-odbc/`** → [`.github/instructions/mssql-odbc.instructions.md`](../.github/instructions/mssql-odbc.instructions.md) (authoritative contract is `msodbcsql`; record deliberate deviations in [`mssql-odbc/docs/parity-deviations.md`](../mssql-odbc/docs/parity-deviations.md))
- **`mssql-py-core/`** → [`.github/instructions/mssql-py-core.instructions.md`](../.github/instructions/mssql-py-core.instructions.md) and (for pool code) [`.github/instructions/async-pool.instructions.md`](../.github/instructions/async-pool.instructions.md)
- **`mssql-js/`** → [`.github/instructions/mssql-js.instructions.md`](../.github/instructions/mssql-js.instructions.md)
- **`mssql-sqlcmd/`** → keep `cfg(target_pointer_width = "64")` gating intact for `win-x86` builds, avoid linking OpenSSL on Linux (loaded dynamically at runtime), and preserve the strict telemetry allowlist in [`mssql-sqlcmd/docs/telemetry.md`](../mssql-sqlcmd/docs/telemetry.md).

---

## 4. End-to-End Feature Workflow

```mermaid
flowchart LR
    P["1. Plan & Review<br/>plan-then-rubber-duck"] --> S["2. Check Spec & Ledger<br/>docs/protocols/"]
    S --> T["3. Implement Slices<br/>tdd-protocol-slice<br/>protocol-to-tests<br/>spec-cited-comments"]
    T --> A["4. Harden Tests<br/>audit-test-honesty<br/>variant-hunting<br/>harvest-lesson"]
    A --> D["5. Completion Gate<br/>definition-of-done<br/>bfmt / bclippy / nextest"]
    D --> PR["6. Draft PR & Review<br/>pr-workflow<br/>code-review"]
```

- **Non-trivial features:** Start with [`plan-then-rubber-duck`](../.github/skills/plan-then-rubber-duck/SKILL.md)
  to catch wire, concurrency, cancellation, and FFI issues before coding.
- **Wire changes:** Implement in vertical slices using [`tdd-protocol-slice`](../.github/skills/tdd-protocol-slice/SKILL.md)
  (RED → GREEN → FALSIFY → SYNC) with [`spec-cited-comments`](../.github/skills/spec-cited-comments/SKILL.md).
  Record verified spec-vs-server surprises via [`spec-ambiguity-ledger`](../.github/skills/spec-ambiguity-ledger/SKILL.md).
- **Test quality:** Sweep new tests with [`audit-test-honesty`](../.github/skills/audit-test-honesty/SKILL.md).
  After any non-trivial bug, run [`variant-hunting`](../.github/skills/variant-hunting/SKILL.md) and
  [`harvest-lesson`](../.github/skills/harvest-lesson/SKILL.md).
- **Before opening/marking ready:** Run [`definition-of-done`](../.github/skills/definition-of-done/SKILL.md)
  and follow [`.github/instructions/pr-workflow.instructions.md`](../.github/instructions/pr-workflow.instructions.md)
  (draft PR first, linked GitHub issue or ADO work item, filled [`.github/PULL_REQUEST_TEMPLATE.md`](../.github/PULL_REQUEST_TEMPLATE.md)).

---

## 5. Core Conventions Checklist

- **License header** on every `.rs` file:
  ```rust
  // Copyright (c) Microsoft Corporation.
  // Licensed under the MIT License.
  ```
- **Module layout:** `foo.rs` declares `pub mod` items; implementations live in `foo/`.
- **Naming & visibility:** `Tds` prefix on core public types in `mssql-tds`; default new internal
  items to `pub(crate)`.
- **Errors & panics:** `thiserror` + `TdsResult<T>`. No `unwrap()`/`expect()`/`panic!` on wire or
  caller-input paths (`mssql-odbc` and `mssql-rs` forbid panics in non-test code altogether).
- **Async & cancellation:** No blocking work on Tokio workers; propagate `CancelHandle`; respect
  workspace `await_holding_lock`, `await_holding_refcell_ref`, and `large_futures` lints.
- **Performance:** Borrow (`&T`, `&[T]`, `&str`, `Cow`) and reuse buffers on per-row, per-column,
  per-token, and per-packet hot paths (see [`.github/copilot-instructions.md`](../.github/copilot-instructions.md#performance-and-data-movement)).
- **Comments & docs:** Explain *why* and cite specs/references; no AI slop. Package-facing READMEs
  (`mssql-tds/README.md`, `mssql-mock-tds/README.md`, `mssql-py-core/README.md`,
  `mssql-sqlcmd/README.md`, `mssql-js/npm/*/README.md`) must stay concise and use **absolute**
  links.
- **Git:** Branch `dev/<user>/<feature-name>`; imperative commit subjects without conventional
  prefixes (`Add ...`, `Fix ...`, `Refactor ...`).

---

## 6. Validation & Testing Matrix

Never use bare `cargo test` — this repository uses `cargo nextest` and `cargo-llvm-cov`
(configured in [`.cargo/config.toml`](../.cargo/config.toml) and [`.config/nextest.toml`](../.config/nextest.toml)).

| Scope | Commands |
|---|---|
| Format (workspace + `mssql-py-core`) | `.\scripts\bfmt.ps1` (Windows) or `./scripts/bfmt.sh` (Unix); workspace-only: `cargo bfmt` (check `mssql-mock-tds-py/` separately when modified) |
| Lint (`mssql-tds` prod-config + workspace + `mssql-py-core`, `-D warnings`) | `.\scripts\bclippy.ps1` (Windows) or `./scripts/bclippy.sh` (Unix) — also runs `cargo clippy --frozen -p mssql-tds --lib -- -D warnings` (unlike workspace-only `cargo bclippy`, which enables `--all-features`); check `mssql-mock-tds-py/` separately when modified |
| Targeted unit tests | `cargo nextest run -p mssql-tds --lib <filter>` (or `-p mssql-rs`, `-p mssqlodbc`, `-p mssql-mock-tds`, `-p mssql-sqlcmd`) |
| Full workspace tests + coverage | `cargo btest` |
| Live SQL Server integration (`mssql-tds`) | Start SQL Server via `dev/dev-launchsql.sh`, configure `.env` (see [`mssql-tds/tests/TRANSPORT_TESTS_README.md`](../mssql-tds/tests/TRANSPORT_TESTS_README.md)), then `cargo nextest run -p mssql-tds --test <name>` |
| Opt-in `mssql-tds` suites | Float16 vectors: `VECTOR16_TEST=1` + `--run-ignored ignored-only -E 'test(vector16)'`; Kerberos: `KERBEROS_TEST=1` (uses `kerberos-test/`) |
| `mssql-odbc` unit, Miri & e2e | `cargo nextest run -p mssqlodbc`; buffer safety under Miri: `cargo +<miriToolchain> miri nextest run --frozen -p mssqlodbc --lib --profile miri-odbc` (`miriToolchain` in [`.pipeline/templates/validation-stages.yml`](../.pipeline/templates/validation-stages.yml), setup in [`mssql-odbc/docs/testing.md`](../mssql-odbc/docs/testing.md)); live e2e: `cd mssql-odbc/tests/e2e && ./run_e2e.sh` (use `--compare-with-msodbcsql` for parity) |
| `mssql-py-core` (excluded crate) | Rust unit tests inside `mssql-py-core/`; Python suite: `./dev/test-python.sh` (`--skip-integration` or `--mssql-python`) |
| `mssql-js` | From `mssql-js/`: `yarn build && yarn buildapi && yarn test && yarn lint && yarn format:check` |

---

## 7. Common Pitfalls

1. **Forgetting the excluded crates:** Root `cargo bfmt`/`bclippy`/`btest` skip `mssql-py-core` and
   `mssql-mock-tds-py` because they are excluded from `Cargo.toml`. Use
   `.\scripts\bfmt.ps1` / `.\scripts\bclippy.ps1` for `mssql-py-core`, and run `cargo fmt` /
   `cargo clippy` separately inside `mssql-mock-tds-py/` when it is touched.
2. **Wrong ODBC package flag:** Directory is `mssql-odbc/`, but the Cargo package name is
   `mssqlodbc` (`-p mssqlodbc`).
3. **Arguing ODBC behavior from the spec:** `msodbcsql` is the parity contract; verify against
   reference source and live `--compare-with-msodbcsql` measurements.
4. **Asymmetric ODBC attributes:** Adding a setter without its matching getter (returning `HY092`
   on read-back) is a recurring bug.
5. **Testing only pre-flush payloads:** `PacketWriter` buffers until `max_payload_size` overflow or
   `finalize()`. Error and cancellation recovery behave differently before vs. after a wire flush.
6. **Adding platform guards prematurely:** Grep CI configs, `kerberos-test/`, and existing tests
   before rejecting a feature as OS-specific — cross-platform support may already exist.
7. **Missing linked work item on PR:** `.github/workflows/pr-linked-issue-check.yml` fails PRs that
   omit a GitHub issue (`#123`) or Azure DevOps work item link.
