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
- Keep TDS protocol logic in `mssql-tds`; do not duplicate wire framing or type decoding here.
- When changing `mssql-py-core/README.md`, keep links absolute (it is published verbatim to PyPI).
- For documented platform compatibility, does the stated version range match the actual
  selector? Check both sides of each boundary and the surrounding heading hierarchy.

## Testing

- Reuse existing pytest fixtures and environment helpers from `conftest.py` and sibling test files;
  do not invent new connection-setup patterns.
- When asserting observed configuration, does the expectation use the driver's canonical form?
  Exercise accepted equivalent spellings, such as uppercase and compact UUIDs, rather than
  comparing normalized values with raw environment text.
- For transport-specific integration tests, can server policy override the requested mode?
  Assert the observed mode on the connection under test; required harness legs must fail, not
  skip, on a mismatch. Test both matching and overridden observations.
- If tested code mutates an environment variable, does teardown restore it when initially
  absent as well as present? Register the key with `monkeypatch.setenv` before the call and
  assert restoration for absent, empty, and non-empty initial values.
- Assert code-under-test environment changes before any nested monkeypatch context exits;
  that context's teardown can restore its setup value and mask missing cleanup in the code.
  For one-shot entrypoints, assert the value observed by the invoked worker instead of claiming
  the entrypoint restores process state.
- Run Python suites via `./dev/test-python.sh` (or `--skip-integration` / `--mssql-python` as
  needed) and Rust unit tests via `cargo nextest` inside `mssql-py-core/`.
