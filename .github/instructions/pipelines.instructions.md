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
- Never run unguarded `brew install`, `brew uninstall`, `brew upgrade`, `brew reinstall`, or `brew update` in `.pipeline/**`: hosted Intel macOS runners lost Homebrew bottles in September 2026, so upgrading or reinstalling a pre-installed formula triggers multi-minute from-source builds. Guard every fallback `brew install` with `command -v <cmd>` or `brew list --versions <formula>` and set `HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1`. `.pipeline/scripts/test_macos_brew_guards.py` sweeps every `.pipeline/**/*.{yml,yaml}` and `.pipeline/scripts/**/*.sh` file.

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

Add a new job only for a different OS or architecture, isolation the existing jobs cannot provide, or work that would push a job past its timeout. Explain why in a YAML comment.

## Template parameters and their guards

A template parameter that selects an input (producer job, output step, artifact or path) must drive every guard, pattern and download that depends on that input. Otherwise, inline the value. A guard that hard-codes one value turns every non-default override into a failure. Pin the coupling with a test that derives the expected guard from the selector actually wired. Then mutate either side: the test must fail.

## Overlapped background steps and startup budgets

- **Pin overlapped resources against intervening housekeeping.** Any image, file, or state produced by a background step before intervening steps run can be evicted by housekeeping (such as disk-pressure `docker image prune -af` in a container wrapper) if nothing holds a live reference until the consumer step. Before shipping an overlap, ask what intervening steps can prune or clean that resource and how the pin is released on both success and failure. Pin the contract with a test that executes the real intervening wrapper under its eviction trigger between background completion and consumption, plus a failure-cleanup test confirming later housekeeping can reclaim the resource once the pin is removed.
- **Charge every startup phase to one absolute deadline and bound teardown.** Helper scripts that compute a relative phase budget before launch and start a fresh deadline in readiness, or call external CLIs (preflight, launch, liveness, diagnostics, cleanup) without a wall-clock bound, can overrun their budget or hang past the outer step timeout and skip scripted cleanup. Ask whether every CLI call is bounded, whether launch and readiness share one absolute deadline capped at the total budget, and whether total budget plus bounded diagnostics and cleanup fit inside the step's `timeoutInMinutes`. Test with a delayed launch whose launch + readiness crosses the total budget (must fail) alongside a within-budget launch (must pass), plus hung launch, preflight, diagnostics, and cleanup cases that exit inside their bounds. Size the injected phase delays so their sum alone exceeds the total budget with zero polling overhead, while each individual phase stays below a freshly reset per-phase limit.
- **Keep serial CI helper tests off production poll and kill-grace floors.** Serial pipeline-script unit tests that exercise timeout-bounded wrappers with production poll intervals (`sleep 2`) and kill-grace delays (`sleep 5`) quietly add minutes to the job's critical path. Ask whether new or changed helper tests add noticeable wall-clock sleep to a serial CI step, expose validated optional poll/kill-grace overrides (preserving production defaults when unset), pin invalid/default/override behavior in unit tests, and keep timing-test budgets as small as possible while still satisfying `sum(injected delays) > total_budget` and `each_phase < per_phase_limit`.
- **Generate test credentials instead of hardcoding password-shaped literals.** Pipeline helper tests that embed password-shaped string literals (even against mocks) trip credential scanners and break generated-credential redaction checks. Ask whether every test credential comes from a single module-level generator (such as `secrets.token_hex`), and assert the generated value does not appear in captured stdout or stderr.

## Shell fallback installs and static script auditors

- **Model real off-`PATH` package-manager layouts in fallback installs and fixtures.** Package managers often place unversioned shims or keg-only binaries in a formula-private directory outside default `PATH` (such as `<prefix>/libexec/bin`), and a fallback fixture that writes stub binaries directly into the mocked `PATH` directory masks a missing `PATH` export. Ask where the real package manager places the exact command names invoked after installation, whether the script resolves and validates that prefix directory before prepending it to `PATH` (for both the current step and downstream steps), and whether the fallback test materializes stubs strictly in that off-`PATH` directory while keeping the initial mocked `PATH` clean.
- **Unwrap shell execution prefixes in static pipeline command auditors.** A static script auditor that strips only inline `VAR=VAL` assignments and `env` before matching a restricted command silently accepts invocations hidden behind shell execution wrappers (`command`, `exec`, `time`, `nohup`, `nice`, `sudo`) or env-clearing flags (`env -i`, `env -u`). Ask whether the auditor normalizes all shell execution wrappers and env-mutating flags through one shared helper while keeping query-only flags (such as `command -v`/`-V`) distinct from execution, and pin wrapper-prefixed disallowed mutants alongside read-only query controls.
- **Apply YAML scalar folding (or fail closed) in stdlib pipeline extractors.** A stdlib-only YAML script extractor that recognizes folded block scalars (`>`) or multi-line plain/quoted scalars without applying YAML line-folding semantics splits a single wrapped command across artificial newlines and misses disallowed invocations. Ask whether every accepted YAML scalar style is folded according to YAML 1.2 (or rejected explicitly), and pin folded `>` and multi-line scalar mutants that split a disallowed command across lines.
- **Track guaranteed shell environment state conservatively across control flow and reassignments.** Linear `export` tracking in a static shell auditor treats exports inside untaken `if`/loop/subshell/`&&` branches as guaranteed afterward and misses bare reassignments (`VAR=`, `VAR=0`) or `export -n` that clear an earlier export. Ask whether exported state is intersected across all branches on join points and invalidated on every reassignment or un-export, and pin branch-only-export, bare-reassignment, `export -n`, conditional-list, subshell, and loop-escape mutants alongside all-branch-export controls.
