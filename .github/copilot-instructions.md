# Copilot Instructions — mssql-rs

## Project Overview

Rust implementation of the TDS (Tabular Data Stream) protocol for SQL Server. Cargo workspace with multi-language FFI bindings.

| Crate | Purpose | Edition |
|---|---|---|
| `mssql-tds` | Core TDS protocol library | 2024 |
| `mssql-js` | Node.js bindings (NAPI-RS) | 2024 |
| `mssql-tds-cli` | Interactive CLI client | 2024 |
| `mssql-mock-tds` | Mock TDS server for testing | 2024 |
| `mssql-py-core` | Python bindings (PyO3/maturin) — **excluded from workspace** | 2021 |
| `mssql-odbc` | ODBC driver (msodbcsql18) | 2026 |

## Build / Test / Lint

### Pre-Push Checklist (Windows)

```powershell
cargo bfmt              # format check (workspace only)
cargo bclippy            # lint — -D warnings fails the build on any warning (never skip)
cargo btest              # test with coverage via nextest
```

`cargo bfmt` skips files pulled in with `include!` (such as `mssql-tds/src/connection/tds_client/tests/*.rs`). When a change touches one, also run `rustfmt --edition 2024 --check` on it and format the lines you changed.

`mssql-py-core` and `mssql-mock-tds-py` are excluded from the workspace, so use `scripts/bfmt.*` and `scripts/bclippy.*` (`.ps1` on Windows, `.sh` on Unix) rather than workspace-only `cargo bfmt` / `cargo bclippy` whenever either crate, or a crate it depends on (`mssql-tds`, `mssql-mock-tds`), is touched:

```powershell
.\scripts\bfmt.ps1      # fmt check: workspace + mssql-py-core + mssql-mock-tds-py
.\scripts\bclippy.ps1   # clippy: workspace + mssql-py-core + mssql-mock-tds-py
```

### Cargo Aliases (defined in `.cargo/config.toml`)

- `cargo bfmt` → `cargo fmt -- --check`
- `cargo bclippy` → `cargo clippy --workspace --frozen --all-features --all-targets -- -D warnings`
- `cargo btest` → `cargo llvm-cov nextest --workspace --frozen --no-report --all-targets --no-fail-fast --profile ci --success-output immediate`

### JS (mssql-js)

```powershell
cd mssql-js
yarn install
yarn build               # NAPI-RS native addon
yarn test                # tsc + AVA
yarn lint                # ESLint, zero warnings
yarn format:check        # Prettier
```

### Test Infrastructure

- **Test runner:** `cargo nextest` / `cargo btest` (never bare `cargo test`)
- **Coverage:** `cargo-llvm-cov`, 85% diff coverage target in CI
- **CI profile:** `.config/nextest.toml` — 5 retries, JUnit XML output
- **Mock server:** `mssql-mock-tds` crate for unit/integration tests without a live SQL Server
- **Integration tests** require a `.env` file with connection details (uses `dotenv` crate)
- **Rust tests:** Unit tests in `#[cfg(test)]` inline modules for pure logic; integration tests in `tests/` directory (do not add `#[cfg(test)]` modules for integration tests)
- **Python tests:** Shared fixtures, helpers, and env-loading conventions live in `conftest.py`
- **Test patterns:** Do not invent new test patterns; reuse existing fixtures, helpers, and env-loading conventions from sibling test files (`conftest.py` for Python)
- **Kerberos tests:** Gated by `KERBEROS_TEST=1` env var; CI uses Docker-based Kerberos setup in `kerberos-test/`

## Code Conventions

### File Header

Every `.rs` file must start with:

```rust
// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
```

### Naming

- `Tds` prefix for core public types: `TdsClient`, `TdsTransport`, `TdsResult`, `TdsConnectionProvider`, `TdsTokenStreamReader`
- Standard Rust conventions: `snake_case` functions, `PascalCase` types, `SCREAMING_SNAKE_CASE` constants

### Architecture Patterns

- **Layered:** Transport → IO (packet reader/writer) → Token stream → Message → Client API
- **Module organization:** File `foo.rs` declares `pub mod` items, implementations live in `foo/` subdirectory
- **Error handling:** `thiserror` derive macros, `TdsResult<T>` type alias in `core.rs`
- **Async:** Tokio runtime, `async-trait` for async trait methods
- **Visibility:** Use `pub(crate)` for internal APIs, deliberate public surface
- **Tracing:** `tracing` crate (`debug!`, `error!`, `info!`, `trace!`, `#[instrument]`)
- **Cancellation:** `CancelHandle` wrapping `tokio_util::CancellationToken`
- **Authentication:** Two-phase resolution (validate inputs → resolve method) in `connection/`. Kerberos/GSSAPI for integrated auth cross-platform.
- **Async state size:** Box new non-primitive fields in long-lived client-context structs when it keeps async state smaller.

### FFI Patterns

- **JS:** `#[napi]` attributes, `Arc<Mutex<TdsClient>>` for thread safety
- **Python:** `#[pymodule]`, `#[pyclass]` via PyO3
- **ODBC:** `#[unsafe(no_mangle)] pub extern "C"` functions

## Git Conventions

### Commits

- Imperative tense: "Add", "Fix", "Refactor" (not "Added", "Fixes")
- Short subject lines, no body unless needed
- This repo does **not** use conventional commit prefixes (`feat:`, `fix:`, etc.)

### Branches

- Feature branches: `dev/<developer>/<feature-name>`
- Default branch: `main`

### Pre-Commit Hook

The hook at `dev/hooks/pre-commit` auto-runs `cargo fmt` on workspace + `mssql-py-core` + `mssql-mock-tds-py` and blocks the commit if formatting changes are detected. Install with:

```bash
./setup-hooks.sh
```

## Code Quality — No AI Slop

- No verbose comments restating what the code does — Rust is expressive enough
- No filler phrases: "This ensures that...", "In order to...", "It's worth noting..."
- No redundant validation or duplicate logic
- No multi-line explanations of obvious test steps
- No excessive blank lines or formatting noise
- Doc comments (`///`) should add value — explain *why*, not *what*
- Would a senior Rust engineer roll their eyes at this? Then don't write it.
- Package-facing READMEs (`mssql-tds/README.md`, `mssql-mock-tds/README.md`,
  `mssql-py-core/README.md`, `mssql-sqlcmd/README.md`, and
  `mssql-js/npm/*/README.md`) are user-facing package documentation.
  Update them when relevant to consumers, keeping content concise and links
  absolute. Put detailed implementation and maintainer procedures in linked guides.

## What NOT to Do

- Don't add dependencies without `--frozen` working (update `Cargo.lock` explicitly)
- Don't add guards, rejections, or platform checks without grepping the codebase first — check CI configs, test infrastructure (`kerberos-test/`, `tests/`), and README for existing support. A spec saying "X is platform-specific" doesn't mean this codebase hasn't already solved it cross-platform.

## Performance and Data Movement

Performance is a primary design constraint. Treat copies, allocations, conversions,
locks, and network round trips as costs that require justification on hot paths.

When processing rows, tokens, packets, parameters, or FFI buffers:

- Prefer borrowing existing data with `&T`, `&[T]`, `&str`, or `Cow` over cloning,
  copying, or materializing temporary owned values.
- Prefer slices and views over copied sub-`Vec`s, and reuse existing buffers and
  capacity where possible.
- Avoid `clone()`, `to_owned()`, `to_vec()`, `collect::<Vec<_>>()`, and temporary
  wrapper objects in per-row, per-column, per-token, and per-packet loops.
- Preserve borrowed data through helper boundaries; do not force ownership merely
  because a helper currently accepts an owned value.
- Use lifetime parameters when they express that a returned reference is tied to an
  input snapshot, such as `&'a [ColumnBinding] -> &'a ColumnBinding`.
- Use direct typed delivery when source and destination representations match.
  Defer conversion and allocation until the fast path cannot be used.
- Do not replace a borrow with a copy solely to satisfy the borrow checker. First
  consider narrowing scopes or restructuring the API.
- A copy is acceptable when it is required for ownership, concurrency, safety, or
  a measured improvement. State the reason in the change or review.
- Do not use `unsafe` to avoid a copy unless the safety invariant is explicit,
  narrow, and reviewed.

For performance-sensitive changes:

- Start from a measured hot path or workload. Prefer a benchmark, profile,
  allocation measurement, or before/after workload over source-level intuition.
- Preserve the existing behavior on fallback paths. A fast path must be guarded
  by an exact representation or state invariant, and unsupported or boundary
  cases must continue through the established conversion or error path.
- Treat async continuation state, lock ordering, cancellation, timeout accounting,
  and packet synchronization as part of correctness when removing awaits or
  moving work between synchronous and asynchronous paths.
- Do not add `#[inline]` or other hints by habit. Use them for small, profiled
  dispatch or conversion boundaries and let the compiler decide for larger code.
- Make conditional snapshots and metadata work lazy when the common path does not
  need them.
- Record user-visible performance behavior and intentional trade-offs in the
  component README or a behavior guide linked from it when the optimization
  changes architecture or buffering.

## Protocol References & Agent Skills

### Feature & Architecture Guide

- [docs/adding-features.md](../docs/adding-features.md) — repository crate map, `mssql-tds` layering, feature implementation playbooks (wire capabilities, connection options, data types, consumer crates), validation matrix, and common pitfalls.

### Wire Specifications (`docs/protocols/`)

- [docs/protocols/README.md](../docs/protocols/README.md) — links to official `[MS-TDS]` and `[MC-SMP]` Open Specifications and documents the optional gitignored local Markdown cache (`docs/protocols/.local/MS-TDS.md`, `MC-SMP.md`, `section-index.md`; do not hand-edit or commit).
- [spec-ambiguities.md](../docs/protocols/spec-ambiguities.md) — hand-maintained ledger of verified spec-vs-SQL-Server discrepancies. Consult before implementing protocol sections.

### Repository Skills (`.github/skills/`)

| Skill | Use for |
|---|---|
| [plan-then-rubber-duck](./skills/plan-then-rubber-duck/SKILL.md) | Vertical-slice plan + `rubber-duck` design review before non-trivial protocol, async, or FFI work |
| [tdd-protocol-slice](./skills/tdd-protocol-slice/SKILL.md) | RED → GREEN → FALSIFY → SYNC loop for TDS/SMP wire slices |
| [protocol-to-tests](./skills/protocol-to-tests/SKILL.md) | Independent-oracle fixed-bytes, round-trip, shape, scale, and cross-path tests from spec sections |
| [spec-cited-comments](./skills/spec-cited-comments/SKILL.md) | Citing `MS-TDS` / `MC-SMP` sections, reference drivers, and the ambiguity ledger in wire comments |
| [spec-ambiguity-ledger](./skills/spec-ambiguity-ledger/SKILL.md) | Consulting and recording empirical spec-vs-server discrepancies in `docs/protocols/spec-ambiguities.md` |
| [audit-test-honesty](./skills/audit-test-honesty/SKILL.md) | Catching tautological, vacuous, swallowed, or single-point tests before PR review |
| [variant-hunting](./skills/variant-hunting/SKILL.md) | Sweeping sibling features and uncovered shape/scale/path axes after fixing a bug |
| [harvest-lesson](./skills/harvest-lesson/SKILL.md) | Turning hard bugs into durable guidance or gate updates, backed by falsified regression tests |
| [curate-agent-guidance](./skills/curate-agent-guidance/SKILL.md) | Auditing and deduplicating Copilot skills and instructions on explicit requests without losing audience-specific checks |
| [definition-of-done](./skills/definition-of-done/SKILL.md) | Sweeping sub-items and deferred edges before declaring a track complete |
| [code-review](./skills/code-review/SKILL.md) | Reviewing PRs and diffs against repo conventions and reference drivers |
| [address-review-feedback](./skills/address-review-feedback/SKILL.md) | Triage, root cause, variant hunt, fix, prevention and a brief in-thread reply or recorded summary disposition for review threads and "Needs a closer look" summaries |

### Path-Scoped Instructions (`.github/instructions/`)

Automatically applied by `applyTo`: [pr-workflow](./instructions/pr-workflow.instructions.md), [pipelines](./instructions/pipelines.instructions.md), [protocols](./instructions/protocols.instructions.md), [mssql-tds](./instructions/mssql-tds.instructions.md), [mssql-mock-tds](./instructions/mssql-mock-tds.instructions.md), [mssql-odbc](./instructions/mssql-odbc.instructions.md), [mssql-odbc-bench](./instructions/mssql-odbc-bench.instructions.md), [mssql-py-core](./instructions/mssql-py-core.instructions.md), [async-pool](./instructions/async-pool.instructions.md), [mssql-js](./instructions/mssql-js.instructions.md), and [mssql-rs](./instructions/mssql-rs.instructions.md).
