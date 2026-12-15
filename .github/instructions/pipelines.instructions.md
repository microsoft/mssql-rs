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
