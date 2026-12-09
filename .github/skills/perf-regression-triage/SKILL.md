---
name: perf-regression-triage
description: Diagnose and fix benchmark regressions in mssql-tds, mssql-odbc, and sibling crates
  using controlled A/B measurements, commit ladders, symbol-resolved profiling, and causal
  ablations — exhausting zero-semantic-risk optimizations before considering any behavioral
  trade-off. Use when CI perf gates flag a regression or when optimizing a hot path.
---

# Performance Regression Triage

Guessing from a large diff or an unprofiled hypothesis produces weak fixes or unnecessary
behavioral compromises. Attribute the regression empirically first, prove each component with a
causal ablation, and exhaust zero-semantic-risk wins before touching driver semantics.

## When to use

- A CI or local perf-lab run flags a regression against a pinned baseline or reference driver.
- Optimizing a high-frequency path (`SQLFetch`, `SQLGetData`, `SQLDescribeColW`, row decoding,
  packet framing, wire leasing, FFI marshaling).
- Auditing an earlier perf claim before committing code changes.

## When NOT to use

- Correctness bugs with no benchmark or profiling signal.
- Purely micro-optimizing cold paths (connect, prepare, error formatting) without a measured
  workload showing they dominate.

## Steps

1. **Control confounders before blaming code.**
   - Pin both baseline and candidate to the **same** active Rust toolchain (`RUSTUP_TOOLCHAIN`)
     when building a detached baseline worktree, so an older `rust-toolchain.toml` does not mix
     compiler/LLVM changes into a code comparison.
   - Match packet size, MARS mode (`on` / `off` / `legacy-default`), CPU priority/affinity, and
     debug-heap settings (`_NO_DEBUG_HEAP=1` on Windows).
   - Run **interleaved** A/B rounds (alternating forward and reverse order across 3–5 rounds) and
     compare paired per-round deltas alongside pooled medians so thermal/OS drift does not masquerade
     as a speedup or regression.
   - A gate that reads a cost through counters of different scope (SQL Server's worker CPU, or
     its process CPU, which also holds MARS socket I/O) names, for each entry, the counter whose
     scope holds that cost ([`code-review`](../code-review/SKILL.md), "A cost gate reads the
     counter whose scope holds the cost").

2. **Localize with an interleaved commit ladder.**
   - On a long branch or large diff against a pinned baseline, do not guess from source inspection.
   - Check nightly perf logs (when available) or benchmark a short commit ladder across candidate
     inflection points in detached worktrees to isolate which commits moved the needle and by how
     much.

3. **Profile with symbols and inspect codegen.**
   - Build release binaries with symbols without altering optimization flags:
     `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` and `CARGO_PROFILE_RELEASE_STRIP=none`.
   - Collect a sampling profile broken down by API/self-time lines, and inspect symbol sizes to
     catch silent codegen regressions:
     - macro body duplication (`ffi_entry!`) breaking single-call-site inlining,
     - exported wrappers degrading into out-of-line trampolines,
     - out-of-line `Drop` calls on already-disarmed RAII guards,
     - cold error/peek/tracing tails preventing hot callers from inlining,
     - per-row/per-fetch heap allocations, metadata scans, redundant mutex locks, or unchanged
       cache-line writes.

4. **Prove hypotheses with causal ablations.**
   - Isolate each suspected cost in a small, clean worktree ablation and measure paired deltas
     before designing the real fix. Never extrapolate an isolated micro-change or byte-size table
     without a real workload measurement.

5. **Exhaust zero-semantic-risk fixes first.**
   - Prefer structural fixes that preserve exact ODBC/TDS/cancellation/tracing behavior:
     single-call-site macros with cold helpers, splitting cold tails, caching result-set or
     connection invariants (`refresh_metadata_caches()`, `ConnectionWire`), skipping work already
     settled upstream (e.g., `BufferedGetDataRow::next_row_parked`), and guarding empty clears or
     unchanged atomic stores.
   - Before implementing non-trivial state-machine, lock, or FFI changes, run
     [`plan-then-rubber-duck`](../plan-then-rubber-duck/SKILL.md) to verify every edge case
     (panics, cancellation races, deferred columns, parameter arrays, reset/disconnect).

6. **Validate on sibling shapes and tests.**
   - Re-run interleaved benchmarks against both the unpatched head and the pinned baseline
     (same toolchain and legacy toolchain if applicable), plus sibling shapes (fixed vs mixed LOB,
     bound `rowset`, MARS ON and OFF) to verify no regression shifted elsewhere.
   - Add focused unit tests for every new cache, fast-path guard, and fallback invariant, falsify
     each new guard per [`audit-test-honesty`](../audit-test-honesty/SKILL.md#falsification-protocol),
     and run `cargo bfmt`, `cargo bclippy`, and `cargo nextest`.

## Validate

- Baseline and candidate comparisons used the same compiler toolchain and interleaved rounds.
- Every optimization is backed by a before/after measurement and codegen/profile confirmation.
- Sibling benchmarks (including MARS ON/OFF and bound fetch) show no regressions.
- New cache/fast-path invariants are pinned by unit tests that survive falsification, and
  workspace fmt/clippy/tests are green.
