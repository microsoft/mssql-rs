---
description: "Use when modifying Python PyO3/maturin native bindings, bulk copy, async cursors, or Python tests under mssql-py-core/."
applyTo: "mssql-py-core/**"
---

# mssql-py-core Instructions

Crate-specific rules for `mssql-py-core/` (published as `mssql-python-rs`, consumed by
`mssql-python`). Follow repository-wide conventions in
[copilot-instructions.md](../copilot-instructions.md).

- For async pool types, configuration, ownership, deadlines, or cancellation under
  `mssql-py-core/src/pool.rs` / `pool/**`, also follow
  [async-pool.instructions.md](./async-pool.instructions.md).

## Workspace Exclusion (Mandatory Check)

- `mssql-py-core` (and `mssql-mock-tds-py`) are **excluded from the root Cargo workspace**. Root
  `cargo bfmt`, `cargo bclippy`, and `cargo btest` do **not** check this crate.
- Always run `.\scripts\bfmt.ps1` and `.\scripts\bclippy.ps1` on Windows (or `./scripts/bfmt.sh`
  and `./scripts/bclippy.sh` on Unix), or run `cargo fmt -- --check` and
  `cargo clippy --frozen --all-features --all-targets -- -D warnings` inside `mssql-py-core/`.

## PyO3, Async & Ownership Rules

- Respect the Rust edition and PyO3 `abi3` stable-ABI floor configured in
  `mssql-py-core/Cargo.toml`; avoid Python C-API calls unavailable under that ABI feature.
- Release the GIL around blocking or async TDS I/O; never hold the GIL while awaiting network I/O
  or contending on session locks.
- Preserve the separation between the shared Tokio runtime for `PyAsyncConnection` /
  `PyAsyncCursor` (`async_runtime.rs` + `pyo3-async-runtimes`) and synchronous `PyCoreConnection`
  execution.
- Preserve cancellation settlement (`_cancel_and_settle()`), session-ownership handoff, and
  explicit close teardown contracts documented in [mssql-py-core/README.md](../../mssql-py-core/README.md).
- Before ending a transaction on a shared client, can pending results change its transaction
  state? Drain first, then recheck; test both completion methods with unread rows and a batch
  whose trailing statement ends the transaction.
- Prune expired entries (`strong_count() > 0`) before pushing into any connection-scoped `Weak`
  registry, and clear it on close, so long-lived connections that create and drop cursors without
  `commit()` or `rollback()` stay bounded in memory.
- Keep TDS protocol logic in `mssql-tds`; do not duplicate wire framing or type decoding here.
- An `await` added deep in a pool or connection future can fail to compile with `E0275` (overflow
  evaluating whether a future is `Send`). Box that step as a type-erased
  `Pin<Box<dyn Future<Output = _> + Send + '_>>`, as `Isolation::apply` in `pool/session.rs`
  does, rather than raising `recursion_limit`.
- When changing `mssql-py-core/README.md`, keep links absolute (it is published verbatim to PyPI).

## Testing

- Reuse existing pytest fixtures and environment helpers from `conftest.py` and sibling test files;
  do not invent new connection-setup patterns.
- Run Python suites via `./dev/test-python.sh` (or `--skip-integration` / `--mssql-python` as
  needed) and Rust unit tests via `cargo nextest` inside `mssql-py-core/`.
- To prove a call releases the GIL, take the GIL on another thread while the test thread holds it,
  and timestamp the call's return before anything runs Python code (such as formatting a `PyErr`):
  CPython hands the GIL to a waiting thread there, which makes the check pass either way.
