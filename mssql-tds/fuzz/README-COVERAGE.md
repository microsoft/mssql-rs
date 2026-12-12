# Fuzz Coverage Report

This directory contains tools for running fuzz tests with coverage analysis.

## Quick Start

### Generate Combined Coverage Report

```bash
cd mssql-tds/fuzz
./run-fuzz-coverage.sh
```

This will:
1. Run coverage analysis for `fuzz_token_stream`, `fuzz_tds_client`, and `fuzz_mars_sessions`
2. Generate individual HTML reports for each target
3. Create a combined coverage report for targets with a corpus

## MARS conformance

| Target | Independent checks |
|---|---|
| `mssql-tds/fuzz`: `fuzz_mars_sessions` | Two production requests over an in-memory SMP peer: ordered rows and EOF per session, active and cached counts, reuse, two distinct SIDs and two FINs on shutdown. |
| `mssql-odbc/fuzz`: `fuzz_mars_keyword` | First-option precedence, braced and mixed-case values, invalid values, unknown keys, warning flags, and canonical rendering. |
| `mssql-odbc/fuzz`: `fuzz_mars_statements` | Two HSTMTs on one MARS connection. Checks `SQLFetch`/`SQLGetData` values and lengths, `SQLMoreResults`, early close, re-execution, release of statement leases and peer termination. |

Both data-path targets start **after login**. Byte 0 selects frame splitting,
empty DATA and which statement starts first. Up to 24 more bytes select a
cursor and a legal operation for its current state. Every input opens two
overlapping results, fetches on both, cleans up and runs another query. The
keyword target generates up to 16 options but never connects. No installed
SQL Server, ODBC driver manager, reference driver, or network listener is used.

**PR validation:** the Linux container build runs every test of the three
targets with nextest: the retained-seed tests and the generated cases. A failed
build, missing seed set or failed oracle fails the job. To replay the seeds
through libFuzzer instead, pass the individual seed files, not the corpus
directory, so libFuzzer does not mutate them. For example, from
`mssql-odbc/fuzz` in Bash:

```bash
RUSTFLAGS="--cfg fuzzing" cargo +nightly fuzz run fuzz_mars_statements seeds/fuzz_mars_statements/* -- -runs=1 -timeout=10
```

**Portable short check:** set `RUSTFLAGS` to `--cfg fuzzing` in the environment
(`export RUSTFLAGS='--cfg fuzzing'` in Bash or `$env:RUSTFLAGS = '--cfg fuzzing'`
in PowerShell). From the repository root:

```text
cargo nextest run --manifest-path mssql-tds/fuzz/Cargo.toml --bin fuzz_mars_sessions -E 'test(retained_)'
cargo nextest run --manifest-path mssql-odbc/fuzz/Cargo.toml --bin fuzz_mars_keyword --bin fuzz_mars_statements -E 'test(retained_)'
```

These Rust tests feed the committed `seeds/<target>` files to the same oracle
as libFuzzer; no sanitizer or libFuzzer executable is needed. Omit the `-E`
filter to include deterministic generated schedules and option variations.

**Longer mutation run:** on a supported `cargo-fuzz` host, run the target
from its fuzz crate. The first corpus is writable, the second is the retained
seed set. Run the first command in `mssql-tds/fuzz` and the other two in
`mssql-odbc/fuzz`:

```text
cargo +nightly fuzz run fuzz_mars_sessions corpus/fuzz_mars_sessions seeds/fuzz_mars_sessions -- -create_missing_dirs=1 -max_total_time=300 -timeout=10
cargo +nightly fuzz run fuzz_mars_keyword corpus/fuzz_mars_keyword seeds/fuzz_mars_keyword -- -create_missing_dirs=1 -max_total_time=300 -timeout=10
cargo +nightly fuzz run fuzz_mars_statements corpus/fuzz_mars_statements seeds/fuzz_mars_statements -- -create_missing_dirs=1 -max_total_time=300 -timeout=10
```

The scheduled Azure fuzz stage invokes `fuzz-template.yml` for each of the three
targets with `fuzzDurationSeconds: 300` and `retainedSeeds: true`. That mode
requires the seed directory, passes it as the second corpus and propagates the
fuzzer's failure status.

For ODBC corpus coverage use `bash ../../mssql-tds/fuzz/run-fuzz-coverage.sh`
from `mssql-odbc/fuzz`. The coverage runner copies the corresponding retained
seeds into each target's writable corpus.

### View Results (If running with linux UI, else navigate to these folders and get them on Windows)

```bash
# View combined coverage (recommended)
xdg-open coverage-reports/combined/index.html

# View individual target coverage
xdg-open coverage-reports/fuzz_token_stream/index.html
xdg-open coverage-reports/fuzz_tds_client/index.html
```

## Corpus Files

Minimized corpus files are compressed and ready for CI/CD pipelines:

- `corpus-fuzz_token_stream.tar.gz` (~6KB, 126 files)
- `corpus-fuzz_tds_client.tar.gz` (~5.4KB, 121 files)

### Extract Corpus (for CI/CD)

```bash
tar -xzf corpus-fuzz_token_stream.tar.gz
tar -xzf corpus-fuzz_tds_client.tar.gz
```

## Running Individual Fuzz Targets

```bash
# Run with nightly toolchain (required for fuzzing)
RUSTFLAGS="--cfg fuzzing" cargo +nightly fuzz run fuzz_token_stream -- -max_total_time=60
RUSTFLAGS="--cfg fuzzing" cargo +nightly fuzz run fuzz_tds_client -- -max_total_time=60
```

## Minimizing Corpus

After running fuzzing, minimize the corpus to reduce file count:

```bash
RUSTFLAGS="--cfg fuzzing" cargo +nightly fuzz cmin fuzz_token_stream
RUSTFLAGS="--cfg fuzzing" cargo +nightly fuzz cmin fuzz_tds_client
```

Then compress for distribution:

```bash
tar -czf corpus-fuzz_token_stream.tar.gz corpus/fuzz_token_stream/
tar -czf corpus-fuzz_tds_client.tar.gz corpus/fuzz_tds_client/
```

## Requirements

- Rust nightly toolchain
- cargo-fuzz: `cargo +nightly install cargo-fuzz`
- LLVM tools: `rustup component add llvm-tools --toolchain nightly`

## Notes

- The fuzz directory uses its own workspace (separate from parent)
- Always use `+nightly` when running cargo-fuzz commands
- Coverage reports are ignored by git (see .gitignore)
- Corpus archives are checked into git for CI/CD use
