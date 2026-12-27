---
description: "Use when adding or changing Azure Pipelines jobs, pools or steps under .pipeline/. Covers agent pool selection, when to reuse existing jobs, and keeping template parameters coupled to their guards."
applyTo: ".pipeline/**"
---

# Pipeline agent pools

The hosted `Azure Pipelines` pool has a small number of parallel slots shared across all driver projects. Non-macOS jobs consume capacity needed by macOS validation and can delay those jobs, so avoid using the hosted pool for non-macOS work.

| Workload | Pool |
|---|---|
| macOS (`vmImage: macOS-*`) | Primary use of `Azure Pipelines`. |
| x64 Windows or Linux build/test | `${{ parameters.poolName }}`, with an `imageOverride -equals <image>` demand for the image (for example `RUST-W22-SQL25`, `${{ parameters.linuxImage }}`) |
| ARM64 Windows or Linux | `${{ parameters.armPoolName }}` |
| Short utility jobs with no build (initialization, duplicate checks, merging, publishing) | `${{ parameters.utilPoolName }}` |

- Never hardcode a self-hosted pool name in validation templates. Public PR runs pass `RUST-PUBLIC-X64-WUS3`, and the default fails closed for misrouted runs.
- Never use `vmImage: windows-*` or `ubuntu-*` in validation. `test_hosted_azure_pipelines_pool_is_reserved_for_macos` in `scripts/test_sql_pool_keys_runner.py` enforces this for `validation-stages.yml` and `validation-pipeline-ci.yml`.
- Only a small number of infrequent non-macOS jobs may use `Azure Pipelines` when a dedicated pool is not justified. For regular or sustained workloads, use an existing self-hosted pool or establish a dedicated 1ES Hosted Pool.
- Self-hosted Linux agents run Azure Linux 3, which has no `apt-get` or `dpkg`. Run Ubuntu-specific steps inside `ghcr.io/microsoft/mssql-rs/build/ubuntu:22.04` via `.pipeline/scripts/docker-cargo-run.sh`.
- A container that mounts the host Cargo registry must run through `.pipeline/scripts/docker-cargo-run.sh` or pass `-e CARGO_CACHE_AUTO_CLEAN_FREQUENCY=never`; otherwise Cargo's automatic cleanup can delete crates a later `--frozen` step needs. `test_every_pipeline_registry_mount_disables_cache_cleanup` in `scripts/test_docker_cargo_run.py` sweeps every `.pipeline/**` launch.
- Never invoke `brew install`, `brew uninstall`, `brew upgrade`, `brew reinstall`, or `brew update` directly in `.pipeline/**`: hosted Intel macOS runners lost Homebrew bottles in September 2026, so upgrading or reinstalling a pre-installed formula triggers multi-minute from-source builds. Route every macOS Homebrew fallback install through `bash .pipeline/scripts/ensure-macos-brew-pkg.sh [--command <cmd>] <formula>`. `.pipeline/scripts/test_macos_brew_guards.py` enforces a fail-closed read-only `brew` allowlist across every `.pipeline/**/*.{yml,yaml}` and `.pipeline/scripts/**/*.sh` file.

## Prefer existing jobs over new ones

Each new job pays for its own agent, checkout, toolchain setup and Rust build, which often takes 10–15 minutes before any tests run. Add a step to an existing job that already builds the same crate:

- Windows and macOS tests: `build-template.yml`, gated on `enableTests` for the
  main suites. `runSqlPoolKeyTests` also works in a macOS build job without SQL
  Server or coverage instrumentation.
- Linux x64 tests: `build-template-container.yml`.
- `mssql-py-core` tests: reuse the existing steps that build its test binaries
  when the suites share a job. Keep `PYO3_PYTHON` the same, because changing it
  triggers a PyO3 rebuild.

If a check must also run on non-PR builds, give its step a non-PR condition. Do not add a separate job for this. Give each extra nextest run its own profile so its JUnit file does not overwrite another run's results.

When folding one step into another, carry over every setting the removed step had, such as `timeoutInMinutes`, `condition`, and `env`, scoped to the cases it covered. Use the PR's merge-base diff and match setting names at the start of removed lines, so unrelated base changes and shell references such as `$env:` do not show up as removed settings. For a PR targeting `main`, use `git diff origin/main...HEAD -- .pipeline | Select-String -CaseSensitive '^-\s*(timeoutInMinutes|condition|env):'`. Check that each removed setting has a replacement, and pin each carried-over setting in a test.

Add a new job only for a different OS or architecture, isolation the existing jobs cannot provide, or work that would push a job past its timeout. Explain why in a YAML comment.

## Template parameters and their guards

A template parameter that selects an input (producer job, output step, artifact or path) must drive every guard, pattern and download that depends on that input. Otherwise, inline the value. A guard that hard-codes one value turns every non-default override into a failure. Pin the coupling with a test that derives the expected guard from the selector actually wired. Then mutate either side: the test must fail.

For paths skipped by PR validation, ask whether a green PR run could hide a mismatched runner and tool architecture. Derive the expected tool architecture from the selected runner image, not today's literal architecture. Check each caller branch and the receiving task's conditional passthrough, including branches that leave task defaults unchanged. Mutate the image, caller input, and passthrough independently; each must fail its wiring test.

When moving existing steps behind a compile-time branch, keep the tests for the original path and add wiring checks for any new path omitted by PR validation. Ask which branch each test reads and whether its shell fixture still provides the job environment and helper calls. Shared agent state changed during prep needs an `always()` cleanup on the same branch; test restoration after partial setup failure, with and without pre-existing state. When teardown removes credentials, deny that removal in a test and check that the step fails rather than reporting success.

Before removing a test for a job that moved or was retired, check every job and setting it asserts. Keep the assertions for jobs that remain, and change each retained setting independently to verify its assertion still catches a regression.
For shell steps that export pipeline variables, start the fixture with the inherited values the runner supplies and check the final environment in the invoked child process, not just its exit code.

When removing one artifact producer, ask which tests also cover the remaining producers or the shared consumer. Update the fixture rather than deleting those cases. Keep old and new artifacts in the same simulated build and check that independent producer retries and a consumer-stage retry report the latest content.

On failed-job retries, a peer that already succeeded may not run again or publish artifacts for the new attempt. Ask whether each wait can recognize that retained success before it times out. Test a retry where only the waiting job reruns and one where the publisher also reruns; never treat missing timeline data as proof that the publisher is done.

When a producer and consumer queue independently, can the producer expire while the consumer is still within its supported queue and run budgets? Test each lane's actual template values: the producer lifetime must cover both budgets plus release time, its job timeout must allow setup and cleanup, and a watcher that starts later must cover the consumer time still remaining.

When setup runs a process as a different user, ask whether teardown can read its control files with the job's permissions and verify termination independently of the signal's exit status. Test unreadable and malformed control files, a process that exits after signaling, and one that survives the bounded wait. A failure must not skip unrelated cleanup.

Do not signal a persisted PID without checking that it still identifies the process started by this job. Test PID reuse before the first signal and between graceful and forced termination. Before mounting a downloaded disk image or running its tools, verify a pinned digest from the publisher; test that a mismatched download cannot reach the mount.

When a daemon starts before its identity can be saved, ask how teardown verifies ownership if that save never completes. Use evidence scoped to the job attempt, not a shared agent path. Test missing identity with both a matching daemon and a process from another job, then replace the matching process between signals and confirm teardown refuses to signal the replacement.

When a template opts a step into a check through an environment variable that a script reads, testing the YAML that sets the variable and the checker it eventually runs proves nothing about the script in between. Ask: if the script's branch that calls the checker were deleted, would any test fail? Run the real script with its tools stubbed, once with the variable set and once unset. Assert the exact checker arguments (including the report path), that a failing checker fails the step, and that nothing runs when the variable is unset.

In shell tests with stubbed tools, check whether the script prepends a host directory that could take precedence over a stub. Map fixed container paths to fixture directories in the test copy, and probe with a competing executable to verify the stub still receives the call.

On shared agents, use the same explicit job-local Python interpreter for package installs, builds, verification, and test steps. Later PATH prepends can select a previous job's executable; put a competing executable first when testing the invocation. Keep hosted-image system workarounds off shared pools unless the job restores the original state.

When raising a native binding's Python minimum, trace every CI invocation that can compile the binding, including lint, opt-in jobs, and helper-created virtual environments. Do any shell setup steps put the image's Python back ahead of the selected runtime? Test the launched commands with competing interpreters on `PATH`, then smoke-test venv creation and native-library loading in the published image.

When a fixture executes a YAML step's script, does it supply the selected branch's `env:` values, or only substitute macros in the script body? Exercise each supported interpreter choice, including an explicit path with spaces. For steps with sequential artifact waits, check the outer timeout against the sum of those waits and leave time for transfers and cleanup.

Check the full pipeline-helper suite when a job moves behind a compile-time branch. An audit that discovers a hosted pool must inspect the first step of that same branch, including any delegated template.

## Overlapped background steps and startup budgets

- **Pin overlapped resources against intervening housekeeping.** Any image, file, or state produced by a background step before intervening steps run can be evicted by housekeeping (such as disk-pressure `docker image prune -af` in a container wrapper) if nothing holds a live reference until the consumer step. Before shipping an overlap, ask what intervening steps can prune or clean that resource and how the pin is released on both success and failure. Pin the contract with a test that executes the real intervening wrapper under its eviction trigger between background completion and consumption, plus a failure-cleanup test confirming later housekeeping can reclaim the resource once the pin is removed.
- **Charge every startup phase to one absolute deadline and bound teardown.** Helper scripts that compute a relative phase budget before launch and start a fresh deadline in readiness, or call external CLIs (preflight, launch, liveness, diagnostics, cleanup) without a wall-clock bound, can overrun their budget or hang past the outer step timeout and skip scripted cleanup. Ask whether every CLI call is bounded, whether launch and readiness share one absolute deadline capped at the total budget, and whether total budget plus bounded diagnostics and cleanup fit inside the step's `timeoutInMinutes`. Test with a delayed launch whose launch + readiness crosses the total budget (must fail) alongside a within-budget launch (must pass), plus hung launch, preflight, diagnostics, and cleanup cases that exit inside their bounds. Size the injected phase delays so their sum alone exceeds the total budget with zero polling overhead, while each individual phase stays below a freshly reset per-phase limit.
- **Keep serial CI helper tests off production poll and kill-grace floors.** Serial pipeline-script unit tests that exercise timeout-bounded wrappers with production poll intervals (`sleep 2`) and kill-grace delays (`sleep 5`) quietly add minutes to the job's critical path. Ask whether new or changed helper tests add noticeable wall-clock sleep to a serial CI step, expose validated optional poll/kill-grace overrides (preserving production defaults when unset), pin invalid/default/override behavior in unit tests, and keep timing-test budgets as small as possible while still satisfying `sum(injected delays) > total_budget` and `each_phase < per_phase_limit`.
- **Pin `UsePythonVersion` to a version the pool's tool cache carries.** On self-hosted pools the task cannot download a missing version, and with `continueOnError` it leaves no `python` on `PATH`, so later steps exit 127 or silently skip. Template expansion and preview runs never execute the task. Before choosing `versionSpec`, read the cached versions from a real job log on that pool (the task's failure lists them), and make hash-pinned requirements match that interpreter: verify with `pip download --only-binary :all: --require-hashes --platform <tag> --python-version <x.y> --abi cp<xy>`, which fails on a mismatched wheel hash.
- **Bound optional network steps below the job timeout.** `continueOnError` only applies once a step exits, so an optional step that stalls on the network (an upload, a tool download) runs into the job timeout and fails the job anyway. curl's `--max-time` is per try and `--retry` retries timeouts, so the total is roughly `--retry-max-time` plus one `--max-time`, per file. Ask whether every external call in an optional step has a wall-clock bound, and whether the sum of those bounds fits inside the step's `timeoutInMinutes`, which must sit below the job timeout. Probe it against a local socket that accepts and never replies, with the bounds scaled down, and confirm the measured total.
- **Generate test credentials instead of hardcoding password-shaped literals.** Pipeline helper tests that embed password-shaped string literals (even against mocks) trip credential scanners and break generated-credential redaction checks. Ask whether every test credential comes from a single module-level generator (such as `secrets.token_hex`), and assert the generated value does not appear in captured stdout or stderr.

## Best-effort diagnostics in PowerShell steps

- **Keep best-effort native probes from setting the step result.** `PowerShell@2` ends a script with `exit $LASTEXITCODE`, so a diagnostic native call (such as `fsutil`, `sc.exe` or `netstat`) that fails without elevation or on a missing service fails a step whose real work succeeded. Ask whether every function that runs a native command only for diagnostics resets `$global:LASTEXITCODE = 0` in a `finally`. Pin it with a test that stubs each probe to fail, runs the function under the `exit $LASTEXITCODE` epilogue, asserts the stubs ran, and expects exit 0; pair it with a static sweep that every native-calling function in the script carries the reset. Stub every Windows-only cmdlet and unloaded helper the function reaches (CIM, event log, certificate helpers): pipeline-helper tests also run under Linux `pwsh`, and unstubbed host state can abort collection before the probes run.

## Shell fallback installs and static script auditors

- **Model real package-manager layouts and restrictions in fallback installs and fixtures.** Package managers often place unversioned shims outside default `PATH` and mark system runtimes externally managed (PEP 668) whether they are installed on demand or already present on `PATH`, while an optimistic mock that writes permissive stubs straight into the mocked `PATH` directory hides missing `PATH` exports or `externally-managed-environment` failures. Ask where the real package manager installs the invoked binaries, whether an on-`PATH` or fallback interpreter rejects direct `pip install`, and whether the tests cover both on-`PATH` and off-`PATH` externally managed fixtures so only an isolated environment (such as a job-local venv exported onto `PATH`) passes.
- **Centralize guarded package-manager fallback logic in a tested helper and fail closed on direct YAML calls.** Hand-rolling a custom YAML/Bash parser in tests invites endless grammar bypasses (folded scalars, trailing YAML comments, `case` arms, uncalled functions, negated commands, shell execution wrappers), and an overly permissive read-only query exception can still let executable command substitutions (`$(command -v ...)`, `` `command -v ...` ``) slip through. Ask whether mutating tool invocations are funneled through one directly tested helper script while the pipeline-wide scanner enforces a small, fail-closed allowlist of standalone read-only token forms on every non-comment line, and pin bypass mutants across all those syntactic and command-substitution forms against the fail-closed scanner.
- **Guard convention-dependent release build flags with both a repo-wide static scanner and a live `cargo -v` CI check.** When a mixed `crate-type` manifest causes plain `cargo build --release` to silently drop a `[profile.release]` optimization such as LTO, per-site argv unit tests only pin today's known build scripts and miss both newly added `cargo build --release` sites and Cargo-side or `RUSTFLAGS` flag overrides. Ask whether a repo-wide fail-closed static scanner parses YAML via PyYAML (so folded scalars cannot split commands) and tokenizes `cargo` invocations (covering `-r`/`--profile`, pre-subcommand global flags, `cd`/working-directory context, explicit non-target manifests, exact allowlist counts, and structured publish-path checks that reject ancestor directories such as `target`), and whether a PR-run CI build forces a non-`Fresh` compile under `-v` and walks compiler tokens left-to-right for effective last-flag precedence and exclusive crate-type output (not presence `grep`). Pin the scanner with continuation, folded-YAML, `-r`, pre-subcommand-flag, `cd`, non-target-manifest, duplicate-allowlist, and ancestor-publish mutants, and test the live `-v` gate with later-override (`-C lto -Clto=thin`, `-C lto -C lto=off`), extra crate-type (`--crate-type cdylib --crate-type staticlib`), missing/degraded, `Fresh`, and non-zero-exit fixtures.
