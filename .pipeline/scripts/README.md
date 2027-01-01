# SQL Server Configuration Scripts

This directory contains scripts used by the Azure DevOps pipeline to configure and host SQL Server instances for tests.

## sql-host/ — On-demand SQL Server for ARM test stages

Boots a SQL Server docker container on an x64 1ES agent so ARM test jobs can
run against a real SQL Server without depending on a static (ACI) IP address.
The SQL host job and the ARM test jobs run concurrently and rendezvous through
pipeline-artifact sentinels. Fork PR builds receive no secret variables, so the
SA password never crosses a job boundary through pipeline variables. The SQL
host keeps a job-local random password and encrypts it to a per-consumer
ephemeral RSA key exchanged through artifacts. Standalone SQL jobs retain
job-local random passwords.

- **generate-credential-generation.py** — Runs in
  `InitializeValidation.Initialize` after the PR duplicate check (CI explicitly
  reports nonduplicate). Emits only the random, nonsecret
  `SQL_CREDENTIAL_GENERATION` that namespaces every artifact. RNG failure fails
  initialization; there is no fallback.
- **start.sh** — Receives the host's job-local SA password, generates certs
  (adding the host's private VNet IPv4 as an extra SAN via `EXTRA_IP_SAN`),
  starts the SQL container, and publishes the `sql-ready-<instanceId>`
  sentinel carrying the endpoint plus `ca.crt`/`mssql.pem`.
- **poll-for-endpoint.sh / Wait-ForSqlEndpoint.ps1** — Consumer side. Creates
  an ephemeral RSA-3072 key and publishes the public key as `sql-key-<S>`, where
  `<S>` is the consumer's teardown sentinel (`SENTINEL_ARTIFACT_NAME`). Waits
  for the endpoint, then decrypts `sql-cred-<S>` (RSA-OAEP SHA-256) and sets
  the job-local secret `SQL_PASSWORD`, `SQL_PASSWORD_GENERATED`, `DB_HOST`, and
  `DB_PORT`. A missing, undecryptable, or malformed credential fails the step.
- **wait-for-teardown.sh / consumer-state.py** — Serves active consumers once
  by encrypting the password to `sql-key-<S>` and publishing `sql-cred-<S>`.
  Reads the build timeline to skip consumers that succeeded in an earlier
  attempt, wait for the current attempt's sentinels, and fail the SQL host if a
  dependent job fails. Warns about and skips keys under 3072 bits or unreadable
  keys.
- **teardown.sh** — Stops and removes the SQL container and network.

All artifact names are namespaced by the generation ID and stage attempt.
Endpoints also carry the generation ID; both Linux and Windows pollers reject a
mismatch before continuing. Artifacts never contain the plaintext credential, and private keys never
leave the consumer step. A failed dependent job also fails the SQL host, so
**Rerun failed jobs** restarts the host with the consumer. Local tests use a
fake artifact store; artifact uploads and downloads in fork builds require a
scoped live validation.

`scripts/test_shared_sql_credentials.py` runs in both the Windows packaging
checks and a focused Linux build-job step. The suite requires PowerShell on
Windows and Bash with OpenSSL on Linux, so a missing native shell fails rather
than silently skipping that platform's executable regressions. Cases that need
the other platform's shell skip when it is unavailable; without Bash OpenSSL,
the PowerShell cases encrypt test credentials with .NET instead.

See `.pipeline/docs/arm-sql-host-design.md` for the full design.

## Scripts

### PR build work

The glibc container build creates nextest archives only for non-PR distro test
stages. PRs run instrumented tests from source and do not publish or consume
these uninstrumented archives. Debug/release builds, fuzz compilation checks,
and Alpine/musl qualification remain enabled.

Native-only Windows build and macOS test jobs disable `enableJsDeps`; the macOS
build job retains Node/Yarn setup for its JavaScript build.

### Coverage artifacts and job retries

Pipeline artifacts are immutable within a build. Coverage producers append
`System.StageAttempt` and `System.JobAttempt` to their artifact names and expose
that suffix through the `coverageAttempt.value` job output. The merge job downloads
each producer's recorded attempt, so retrying macOS does not discard successful
Windows or Linux coverage or reuse the failed macOS attempt.

The merged artifact is also attempt-scoped (`CoberturaCoverage_<stage>_<job>`).
The comment job downloads the attempt that the merge job reports through its
`coverageAttempt.value` output, so a retry always reports its own attempt's coverage. Existing builds keep their original pipeline
definition, so this applies to newly queued builds, not retries of old builds.
Test failures and optional-coverage policies are unchanged. The merge job cleans
its workspace before downloading so a missing optional artifact cannot leave a
previous attempt's XML in the merge.

`coverage-comment.py` posts the merged report as one sticky PR comment from the
`Coverage_Comment` job: diff coverage from diff-cover against the merge commit's
first parent, overall coverage and the lowest-covered files. It edits its own
earlier comment, found by a hidden marker, and skips posting when a newer build
already wrote it or the PR head has moved past the build's commit. The job loads
the script and its requirements from the target branch; only when the target
branch lacks them does it fall back to the PR's own copy, with a warning.

### Windows Python certificate bootstrap

The shared Windows wheel build, signed-wheel repack, and install-test templates
run `configure-python-certificates-windows.yml` before selecting Python. It exports
the machine and current user's trusted roots to a PEM bundle in
`Agent.TempDirectory` and sets `PIP_CERT` for subsequent tasks. This lets older
bundled pip versions validate HTTPS using the agent's trusted roots during
`UsePythonVersion`'s pip upgrade, without disabling certificate verification.
The failures occurred with pip 23.0.1 on Python 3.10 and pip 24.0 on Python 3.11,
which do not use the Windows trust store by default. The logs show a missing
trusted issuer, not an outdated CA bundle or a Python EOL/download problem.
The presented certificate chain was not inspected, so a corporate CA is a
possible explanation, not a confirmed cause. `PIP_CERT` explicitly aligns pip
with the agent's Windows trusted roots.

If pip still reports `CERTIFICATE_VERIFY_FAILED`, check that the required issuer
is installed in the agent's Windows trusted-root store. `PIP_CERT` replaces pip's
bundled CA roots for subsequent pip calls in the job, including Windows PR
validation. The export is a snapshot of roots already installed on the agent;
it does not include roots Windows might retrieve later through automatic root
updates. An endpoint whose issuer is missing from this snapshot can fail even
if pip's bundled CA roots would have trusted it; there is no certifi fallback.

A Docker timeout reaching
`https://ghcr.io/v2/` is separate: check registry connectivity and the Docker
daemon's proxy/egress configuration on the failing agent pool.

OneBranch Linux wheel jobs use the `tdslibrs.azurecr.io` mirrors for building,
driver injection, wheel repair, and clean-install checks. They install Azure CLI
and reuse `azure-cli-login-template.yml` with the `ACR-Tdslibrs` service connection
before pulling images, as the SQLCMD jobs do. Shared wheel templates retain GHCR
defaults for PR validation; only OneBranch callers select ACR. Image repositories,
tags, architectures, and the unmodified consumer images used by install checks
are unchanged. Both official and non-official pipeline definitions must be
authorized to use the service connection.

The manual `OneBranch/PublishFeeds-Sandbox.yml` pipeline still pulls its Python
build images from GHCR on the same pools and may encounter the same connectivity
failure. Migrating that sandbox to ACR is a separate follow-up.

### docker-cargo-run.sh

Wraps `docker run` and forwards the `MSSQL_RS_PUBLIC` and `MSSQL_RS` Cargo feed
tokens with `cargo:token` providers only for non-PR execution. Azure Pipelines
automatically supplies `BUILD_REASON`; `PullRequest` removes both feeds' token
and provider variables from the Docker process environment and adds no Cargo
credential arguments. Other reasons (or an unset reason for local use) retain
authenticated forwarding for each populated token. Absent, empty, or unresolved
Azure `$(...)` token values are omitted, including their providers. No token
values, lengths, or presence diagnostics are logged.

The Rust distro matrix passes its `docker run` image as
`DOCKER_CARGO_DISTRO_TEST_IMAGE`. For SLES15 only, the wrapper checks the local
image after disk pruning and tries a missing image pull at most three times
(120 seconds per attempt). It reuses cached images and never retries the tests.

PR-only callers must not map feed secrets into their step environments. Shared
PR/CI callers gate those mappings with
`${{ if ne(variables['Build.Reason'], 'PullRequest') }}`; Cargo authentication and
CI feed configuration are already non-PR-only. This wrapper is not a sandbox
against arbitrary PR code, caller-supplied Docker arguments, mounted credentials,
or credentials inherited from an agent. Keeping live feed secrets out of PR jobs,
isolating agents, and limiting service-token permissions remain deployment
requirements. Actual PR secret availability and live permissions have not been
verified by this hardening.

Run the mocked-Docker and template-gating regression tests without Docker or feed
access using `python -m pytest scripts/test_docker_cargo_run.py -q` (Bash required).
The Linux validation job enforces these executable tests; Windows runs the
template checks and skips executable cases only when Bash is not installed.

### stamp-crate-versions.ps1

Stamps the selected crates (by default `mssql-tds`, `mssql-mock-tds`, and `mssql-rs`) from the
first selected crate's source version and aligns their inline `mssql-tds`
dependencies. Official builds retain the source SemVer, including
prerelease/build metadata. Non-official scheduled builds append
`-nightly.YYYYMMDD`; other non-official builds append `-dev.YYYYMMDD.BuildId`.
Existing prerelease suffixes are retained. Non-official source build metadata
is rejected because appending after `+` would not create a prerelease.

```powershell
.\.pipeline\scripts\stamp-crate-versions.ps1 -BuildReason Manual -BuildId 123 -WhatIf
```

`BuildId` must be a positive ASCII decimal integer without leading zeroes, even
on official/scheduled builds. `BuildReason` is an ASCII alphanumeric identifier
starting with a letter (for example `Manual`, `PullRequest`, or `Schedule`).
`IsOfficial` accepts only `True`/`False` (case insensitive). Crate directory names
must be unique bare names containing ASCII letters, digits, `_` or `-`, starting
with a letter or digit; paths/traversal are not supported. `RepositoryRoot` must
not contain control characters or Azure logging commands.

The script deliberately supports a restricted manifest layout, not arbitrary
TOML: one bare `[package]` table with one bare `version` key containing a
double-quoted, single-line SemVer. Core components must fit Cargo's unsigned
64-bit representation. Duplicate declarations, inherited versions, quoted
package keys/table names, multiline package strings and already stamped source
versions fail explicitly. The mock crate requires one single-line inline
`mssql-tds` entry in `[dependencies]`; `mssql-rs` requires one each in
`[dependencies]` and `[dev-dependencies]`. Each uses bare keys, no escaped values
and one literal SemVer `version`. Quoted keys and multiline strings in their
dependency sections (including dev/build and target-specific sections) are
unsupported. Ordinary indentation, comments and LF/CRLF are preserved.
Quoted dependency-name segments in dependency subtable headers are also
unsupported. Target table kinds must be bare (for example
`[target.'cfg(windows)'.dev-dependencies]`, not a quoted `dev-dependencies`
segment); the target selector itself may still be quoted. This restriction also
applies to dependency subtables and escaped quoted table-kind spellings.
Root keys must be bare, and package/dependency/target declarations must use
explicit table headers rather than root dotted or inline assignments.
Target-parent tables (`[target]` or `[target.'cfg(...)']`) may contain only comments
and whitespace; put dependency declarations under their explicit dependency
table headers. These checks do not apply to similarly named metadata keys.
Package metadata arrays of tables (such as cargo-release replacement arrays)
are supported; arrays of package/version, dependency, or target tables are not.
Quoted target selectors may contain closing brackets, and quoted dependency
paths may contain braces; these characters are not treated as table delimiters.
Nested arrays and multiline strings are rejected across the entire manifest
(including package metadata) before section extraction, so array elements or
string contents cannot hide or impersonate declarations. Use ordinary strings
for metadata examples rather than multiline TOML strings. One-dimensional
arrays remain supported. Backslashes in single-quoted literal dependency paths
are preserved; escape sequences in double-quoted dependency values remain
unsupported.
Triple-quote text inside ordinary strings or comments is preserved;
only actual multiline-string delimiters are rejected.
Multiline arrays in package fields or unrelated dependencies are supported, as
are inline feature arrays and comments on table headers. Dependency declarations
are counted only in dependency tables, not in features or metadata. Inline
dependency fields are separated outside quoted strings and arrays, so a
version-like substring inside a path is never treated as the version field.
Renamed dependencies whose `package` is `mssql-tds` are rejected in inline and
table forms, including dev/build and target-specific dependencies, rather than
leaving an alias on an incompatible source requirement. Other renamed packages
remain supported. Dependency field keys must be bare and dependency `package`
names must be unescaped literals so alternate spellings cannot hide an alias.
The reserved `mssql-tds` dependency key must not contain a `package` field: it
must identify `mssql-tds` directly, never rename another package to that key.

All selected source versions and planned replacements are validated before
printing versions, emitting pipeline variables or writing any manifest. A
validation failure in a later manifest leaves earlier manifests unchanged.
This is preflight validation, not a filesystem transaction: an I/O failure
during the write phase can still leave some files updated. `-WhatIf` performs
the same validation without writing files or emitting pipeline variables.
Rejected values are not echoed in validation errors. These checks harden
release inputs and logging; they do not establish a pipeline trust boundary.

The executable regression cases run in the existing release-test CI selector:

```powershell
python -m pytest scripts/test_release_pipeline.py -k crate_stamp -q
```

### Python recovery-authentication tests

Linux x64 PR validation checks the recovery cases in the regular Python JUnit
report. Other cases may skip, but each recovery module must run without skips.
Outside PRs, the Linux x64 job runs just the recovery cases on the container's
Python. On Windows and macOS, the focused recovery suite and the live lifecycle
suite share one native build, with separate JUnit reports.

### clone-mssql-python.sh

Both the macOS cross-repo tests and the full upstream suite against the Rust
ODBC replacement use the full commit SHA in
[`../mssql-python-revision.txt`](../mssql-python-revision.txt) for PR validation.
Non-PR pipeline runs fetch the latest upstream `main` instead. The shared script
uses Azure Pipelines' `BUILD_REASON`: `PullRequest` (or unset for local use) selects
the pin; other reasons, including manual and scheduled CI, select `main`.
Both modes check out detached and log HEAD. A failed fetch is retried twice on
the same ref (15 s apart; set `MSSQL_PYTHON_FETCH_RETRY_DELAY` to change the
delay) to ride out network blips such as DNS failures. Invalid or unavailable
PR pins still fail without falling back to main; an unavailable CI main fails
without using the pin.
PR-description overrides are not supported.

From the repository root, with Bash and Git installed, reproduce the checkout:

```bash
bash .pipeline/scripts/clone-mssql-python.sh
```

The default destination is `../mssql-python` and must not already exist. To avoid
touching a developer checkout, select a new destination explicitly:

```bash
MSSQL_PYTHON_CLONE_DIR=/tmp/mssql-python-pinned bash .pipeline/scripts/clone-mssql-python.sh
```

Existing local workflows such as `dev/test-python.sh --mssql-python` still use
the developer's sibling checkout. Set `BUILD_REASON=IndividualCI` when invoking
the clone script to follow main locally. Use the logged HEAD as the pin to
reproduce a specific CI run.
A source pin does not freeze container tags or package indexes.

SQL-backed Python test failures in the cross-repo ODBC job block PR validation
against the pin. The hosted macOS job checks build, install, and runtime setup
instead. In non-PR CI, SQL-backed test failures in either job report warnings and
mark the test step `SucceededWithIssues` without blocking the pipeline.
Per-file crashes and timeouts reported as test
failures by the ODBC runner follow the same policy. Checkout, build, and
test-harness failures remain blocking in both modes. JUnit results are still
published, including failed tests.

The ODBC runner treats per-file pytest exit 2 as a test failure because a driver
import error can prevent collection. Pytest internal/usage errors (3/4) and
command-launch failures remain harness errors.

Upstream's `pytest.ini` deselects `stress`-marked tests by default. The ODBC job
overrides that with `PYTEST_MARK_EXPR="not slow"` (template parameter
`pytestMarker`), so the same pass also covers multithreaded load from 2 to 100
threads, pool exhaustion, GIL release, and large result sets, under the same
blocking policy as the rest of the suite. Only the `slow` tests, including the
fixed 5-minute sustained-load test, are left out; `pytestMarker: ''` selects
every test. Leaving `PYTEST_MARK_EXPR` unset keeps upstream's default.

Tests can be excluded through `PYTEST_DESELECT` (template parameter
`pytestDeselect`, a list of pytest node IDs passed as `--deselect`). The default
list holds `test_concurrent_connection_gil_release`, which asserts a >2x
wall-clock speedup for 10 concurrent connects; CI agents measure 1.88x-2.82x, so
it fails without a GIL or driver regression
([#762](https://github.com/microsoft/mssql-rs/issues/762)). Remove it once the
upstream test checks GIL release directly instead of a speedup ratio.

The macOS job owns the locally built Rust and source-matched ODBC wheels and
installs upstream editable with `--no-deps`. Its `requirements.txt` supplies
third-party dependencies. Before driver tests, `verify-mssql-python.py` runs as a
pytest smoke check of the installed runtime: direct dependency versions/markers
and the provider ID/driver path. Only the two native version pins are exempt.
New missing/incompatible requirements fail setup; extras or URL requirements
require explicit setup support rather than a custom dependency resolver.

Provider API/id/path drift fails PR/local runs but produces a warning and a
skipped smoke test on non-PR runs. The job publishes the setup result and
always cleans up the upstream checkout. Hosted macOS PR jobs build, install,
and verify the runtime without starting SQL Server. On ACES, the job connects
to remote SQL Server over the P2S VPN after the smoke check succeeds, runs
the driver tests, publishes their results, and tears down the VPN connection.
The main CI VPN signers wait up to 180 minutes for a certificate request to
cover ACES queueing; the paired SQL hosts stay up for that wait and the tests.
Native build, packaging, dependency, and import failures remain blocking.

To advance the pin, review the upstream commit comparison, replace the full SHA,
and validate both cross-repo jobs in the pin-update PR. On macOS, the PR checks
build, install, and runtime verification against that SHA, not SQL-backed
pytest. The ACES macOS suite runs in non-PR CI against upstream `main` and
never updates the pin automatically.

Keep the pin under `.pipeline/`: the public PR pipeline's configured path
exclusions cover documentation and `.github/`, not `.pipeline/`. Both cross-repo
jobs run in `Build_mssql_python` on PRs and in non-PR CI, except dedicated fuzz
and long-haul runs. Duplicate PR validation is reusable only
for a successful run of the same PR head SHA; a pin edit changes that SHA and
must receive fresh validation. Do not exclude the pin from the pipeline's
server-side PR trigger filters.

### Generate-SqlCertificates.ps1
Generates and installs self-signed certificates for SQL Server TLS encryption.

**Parameters:**
- `InstanceName` (optional): SQL Server instance name (default: "MSSQLSERVER")

**Usage:**
```powershell
.\Generate-SqlCertificates.ps1
.\Generate-SqlCertificates.ps1 -InstanceName "SQLDEV"
```

**What it does:**
- Creates a self-signed SSL certificate for SQL Server
- Configures certificate permissions for the SQL service account
- Installs the certificate in the SQL Server registry configuration
- Copies the certificate to the trusted root store
- Restarts SQL Server service to apply changes

Every run first prints a collapsed "Disk sector sizes" group: `fsutil fsinfo
sectorinfo` for C: and each SQL data volume, `Get-PhysicalDisk` sector sizes, and
the `stornvme` `ForcedPhysicalSectorSizeInBytes` override. SQL Server does not
start on disks that report sectors larger than 4 KB. The image normally reports
4 KB, but some agent VMs report 8 KB physical sectors, and SQL Server crashed at
boot on them (PR builds 202458 and 202459; #1133). When SQL Server crashed or
fails to restart on such a disk with no `ForcedPhysicalSectorSizeInBytes`
override, the step prints a `Likely cause` warning. A job cannot fix it: the
override takes effect only after a reboot, so the agent image must set it.

When SQL Server is found already crashed before the step (a Stopped auto-start
instance with a non-zero exit code), or fails to restart, the script prints a
diagnostics summary (service state, ERRORLOG tails, SQL Server and Service
Control Manager events, the bound certificate and its key provider and key-file
ACL, which are read even when the private key cannot be opened, and the disk
sector sizes) and publishes the
full set, including all ERRORLOG files, as the
`sql-startup-diagnostics-<job>-attempt<N>` pipeline artifact. Healthy runs
collect nothing. Diagnostic probes reset `$LASTEXITCODE`, so a failed probe
never fails the step. Covered by `test_generate_sql_certificates.py`.

### Enable-SqlBrowser.ps1
Enables and starts the SQL Server Browser service.

**Parameters:**
- `ServiceName` (optional): Name of the SQL Browser service (default: "SQLBrowser")

**Usage:**
```powershell
.\Enable-SqlBrowser.ps1
.\Enable-SqlBrowser.ps1 -ServiceName "SQLBrowser"
```

**What it does:**
- Checks if SQL Browser service exists
- Sets startup type to Automatic
- Starts the service if not running
- Provides detailed status information

### Enable-SqlProtocols.ps1
Enables Named Pipes and Shared Memory protocols for SQL Server via registry modification.

**Parameters:**
- `InstanceName` (optional): SQL Server instance name (default: "MSSQLSERVER")
- `SqlVersion` (optional): SQL Server version prefix (default: "MSSQL17")
- `RestartService` (optional): Whether to restart SQL Server service (default: $true)

**Usage:**
```powershell
.\Enable-SqlProtocols.ps1
.\Enable-SqlProtocols.ps1 -InstanceName "SQLDEV" -SqlVersion "MSSQL17" -RestartService $true
```

**What it does:**
- Enables Named Pipes protocol via registry
- Enables Shared Memory protocol via registry
- Optionally restarts SQL Server service to apply changes
- Provides detailed configuration status

### run-bounded.sh
Sourced helper providing `run_bounded <seconds> <command...>`. macOS ships no
coreutils `timeout`, so long-running commands are bounded by running them in the
background and killing them on overrun. Deadlines use elapsed wall-clock time,
not the number of polling sleeps, so scheduling delays count too. Returns 124
on timeout. On external `SIGTERM`, `SIGINT`, or `SIGHUP`, it stops the bounded
process group before exiting (`143`, `130`, or `129`), allowing any caller
`EXIT` trap to run, and restores prior `TERM`/`INT`/`HUP` traps on return.

**Environment overrides (for tests):** `RUN_BOUNDED_POLL_SECONDS` (default `2`)
and `RUN_BOUNDED_KILL_GRACE_SECONDS` (default `5`) accept positive decimal
seconds and fail closed with exit `2` before spawning the command or mutating
signal traps when invalid. Covered by `test_run_bounded.py`.

### configure-macos-dns.sh
Mitigates intermittent DNS blackouts on Microsoft-hosted macOS runners'
`192.168.64.1` Apple `vmnet` NAT DNS forwarder by configuring reachable public
resolvers (`1.1.1.1`, `8.8.8.8`) ahead of existing static/DHCP resolvers via
`networksetup -setdnsservers`, flushing `mDNSResponder`, and verifying
`socket.getaddrinfo` (bounded with `run-bounded.sh`) plus HTTPS reachability
(`https://static.rust-lang.org/dist/channel-rust-stable.toml.sha256` and
`https://index.crates.io/config.json`).

Wired as the first step of the hosted `Build_MacOS` and `Build_mssql_python_MacOS` jobs
(`.pipeline/templates/validation-stages.yml` /
`test-mssql-python-macos-template.yml`), `MacOS_universal2`
(`.pipeline/OneBranch/stages.yml`), `MssqlSqlcmd_MacOS`
(`.pipeline/OneBranch/mssql-sqlcmd-jobs.yml`), and `BuildMacOS_universal2`
(`.pipeline/OneBranch/PublishFeeds-Sandbox.yml`).
Shared ACES jobs leave system DNS unchanged.

**Exit contract:** fails open with exit `0` (emitting `##[warning]`) if
required macOS tools are missing, no active network service is found, the
pre-mutation `networksetup -getdnsservers` snapshot fails or returns non-IP
output, external UDP port 53 is unreachable, `sudo -n` is denied, or
post-change verification fails and rollback succeeds. An `EXIT` guard restores
the original static servers or DHCP `Empty` on unexpected failures or handled
`TERM`/`INT`/`HUP` signals before verification completes, preserving the failure status.
Failed restoration emits `##vso[task.logissue type=error]` and exits `1`, so
downstream steps never run on unverified mutated DNS. Forced termination (`KILL`)
or loss of the agent cannot run shell cleanup.

**Environment overrides:** `MACOS_DNS_VERIFY_TIMEOUT_SECONDS` (default 20,
range 1..300), `MACOS_DNS_SETTLE_SECONDS` (default 1, range 0..60) must be
decimal integers without leading zeros. `MACOS_DNS_RESOLV_CONF` (default
`/etc/resolv.conf`) must be an absolute path, without line breaks, to a readable
UTF-8 regular file if present; a missing file or dangling symlink (such as
`/etc/resolv.conf -> /var/run/resolv.conf` on macOS when no resolver is
configured) is allowed because resolver discovery also uses `scutil` and the
authoritative static-DNS snapshot.
Invalid overrides warn and exit `0` before any mutation.
Covered by `test_configure_macos_dns.py` (including a dynamic `.pipeline/**/*.yml`
wiring scanner).

### start-colima-macos.sh
Retained for rollback of the hosted macOS SQL path; no current validation job
selects it. The startup settings below describe the previous configuration.

Boots a Colima VM on a hosted macOS agent from the packaged toolchain, retrying
on transient lima hostagent boot failures and startup timeouts. VM size stays
at the long-standing 4 GiB / 4 CPU.

Nothing is installed or downloaded here. `TOOLCHAIN_DIR` points at a payload
fetched by `.pipeline/templates/macos-docker-steps.yml`; the script puts its
`bin/` on PATH and copies the guest image into
`~/Library/Caches/colima/caches/<cache_filename>`, which is where colima looks
for it by sha256 of the URL it would otherwise download from. So a run contacts
neither Homebrew nor ghcr.io nor github.com. The executable bit is restored on
the way in because Universal Packages do not preserve POSIX modes.

`TOOLCHAIN_DIR` is required, and a payload missing its manifest, any of
`bin/{docker,colima,limactl}`, or its guest image fails the step by name. There
is deliberately no Homebrew fallback: it would reintroduce the dependency this
exists to remove, and a path that only runs when the primary breaks is a path
nothing ever exercises.

Each `colima start` is bounded by `COLIMA_START_TIMEOUT_SECONDS` so a wedged
boot still reaches the delete/retry path rather than running until the pipeline
step timeout. November 16–19 logs showed healthy boots reaching 565s and a
530s PR p95, too close to the previous nominal 540s limit. Startup failures
also increased from 5/121 attempts on macOS 15 to 17/53 on macOS 26 as
`macOS-latest` changed images; the logs do not establish whether those timed-out
boots would eventually finish. The hosted path kept `macOS-latest` and allowed 900s per attempt
and 1920s overall, enough for two full attempts plus cleanup. The old 480s
retry budget prevented any retry after a timeout.

**Environment overrides:** `TOOLCHAIN_DIR` (required), `COLIMA_CPU`,
`COLIMA_MEMORY`, `COLIMA_DISK`, `COLIMA_START_ATTEMPTS` (3),
`COLIMA_START_TIMEOUT_SECONDS` (900), `COLIMA_BUDGET_SECONDS` (1920).
The previous caller allowed 3300s for Colima, SQL Server's 1200s budget,
and cleanup, with a 60-minute wait-step backstop inside the 120-minute jobs.

### build-macos-docker-toolchain.py
Retained for the hosted Colima rollback path; current validation jobs do not
consume the package.

Assembles the macOS docker toolchain payload for one architecture: the install
prefixes of the `docker`, `colima` and `lima` Homebrew bottles, plus the Ubuntu
guest disk image colima boots, plus a `manifest.json` recording versions, source
URLs and digests. Published as a Universal Package by
`.pipeline/macos-docker-toolchain-pipeline.yml`, so the hosted rollback path can install the
toolchain from our own feed rather than reaching Homebrew, ghcr.io and
github.com at job time.

The whole prefix is packaged, not just `bin/`: `limactl` resolves
`../share/lima/lima-guestagent.*` and `../libexec/lima/*` relative to itself, so
a bin-only payload yields a lima that cannot boot a VM. The build fails if the
guest agent is missing rather than shipping one that would.

The three prefixes merge into one tree, so each formula's `LICENSE`, `NOTICE`,
`README.md` and `sbom.spdx.json` — all of which sit at the prefix root — go to
`metadata/<formula>/`. Merged flat they would overwrite each other and leave the
payload describing itself as whichever formula was extracted last.

The guest image is not hard-coded. colima embeds a table of
`<arch> <runtime> <url> <sha512> <filename>` for the image release it expects, so
both the image and the checksum to verify it against are read out of the binary
being packaged — colima 0.10.3 wants colima-core v0.10.4, which a hand-maintained
mapping would get wrong.

Runs on Linux and cross-builds both macOS payloads, so it verifies the Mach-O
architecture of every binary it packs; a mis-resolved bottle fails the build
instead of shipping.

**Usage:** `build-macos-docker-toolchain.py --arch x86_64|arm64 --out <dir>`
`--macos-major` sets the oldest macOS the payload must run on (default 14);
bottles built for an older macOS run on newer hosts, so this is a compatibility
floor rather than a target.

### resolve-toolchain-version.py
Decides whether the toolchain needs republishing, and at what version, so nobody
has to read the feed and pick a number. The payload is a derived artifact — its
bytes are a function of the three bottles, the macOS floor they are selected for,
and `PAYLOAD_FORMAT` — so `payload_identity()` digests exactly those inputs and
the decision falls out of comparing that digest with what is already published.

Nothing is downloaded to decide. Bottle versions and digests come from registry
metadata, and the published side is read back out of the package description,
where publishing records it as `[layout:N id:...]`. The guest image is
deliberately not part of the identity: colima carries the image URL and checksum
in its own binary, so the colima bottle digest already covers it.

A scheduled run that finds upstream unmoved publishes nothing, which keeps the
version history a record of upstream movement rather than of the schedule
firing. Otherwise the version is derived: a patch bump for an upstream release,
a minor bump when `PAYLOAD_FORMAT` changed, since consumers resolving paths into
the tree may have to change with it.

The decision is made once for every architecture rather than per package, so a
given version always means the same build produced all of them — worth more than
skipping the occasional unchanged republish.

**Usage:** `resolve-toolchain-version.py --org <url> --feed <project/feed> --arch
x86_64 --arch arm64 --macos-major 14 [--version X.Y.Z|auto] [--force]`, reading
`SYSTEM_ACCESSTOKEN`; emits `shouldPublish`, `packageVersion` and
`identity_<arch>` as pipeline output variables. `--version auto` is the normal
case — a sentinel rather than an empty string because the run panel refuses to
queue with a blank string parameter. `--describe <manifest.json>
--expect-identity <id>` is the publish side: it composes the description and
fails if the built payload disagrees with what was resolved, which means a
release landed mid-run. Covered by `test_resolve_toolchain_version.py`.

### install-brew-bottle.py
Installs the newest Homebrew bottle of a formula that exists for a given
platform, by reading Homebrew's OCI registry on ghcr.io directly — no `brew`, no
taps, no local Homebrew state. `build-macos-docker-toolchain.py` uses it to
assemble the toolchain payload, cross-building both macOS architectures from
Linux.

Bottles are content-addressed, so the download is verified against the digest the
registry advertises rather than a checksum vendored here. Bottles built for an
older macOS are accepted (they run on newer hosts) but never a newer one; a macOS
major the script doesn't recognize is an error rather than a guess, because
guessing means handing the agent a binary it can't run. Formulas bottled `:all`
are not selected — the CLIs installed here aren't, and taking one blindly is
worse than reporting no match.

Homebrew spells a formula revision two ways: the registry tag is `29.7.2-1` but
the ref names inside it read `29.7.2.<platform>.1`, so the two are matched
separately. Only the newest `MAX_VERSIONS_SCANNED` (15) versions are examined —
each costs a registry round-trip, and this keeps a no-match failure from eating
the caller's install budget before it reports.

**Usage:** `install-brew-bottle.py <formula> <dest-bin-dir>`; prints the resolved
version. `extract_bin` flattens just the executables (what the docker CLI
fallback needs); `extract_prefix` keeps the whole install tree (what a packaged
lima needs). `BOTTLE_ARCH_OVERRIDE` and `BOTTLE_MACOS_MAJOR_OVERRIDE` select a
platform other than the running one — used by the toolchain producer to
cross-build both macOS payloads from Linux, and handy for testing.
Covered by `test_install_brew_bottle.py`.

### start-sql-server-macos.sh
Retained for rollback of the hosted macOS SQL path; the ACES jobs use remote SQL.

Starts the SQL Server test container inside the Colima VM. Retries the image
pull, recreates the container when SQL Server hits a SQLPAL startup crash
(~13% of macOS runs), dumps container state plus logs on every failed attempt,
and exits non-zero when the server never becomes reachable.

The previous hosted jobs were capped at 120 minutes, so startup retries had to leave time
for tests. Every retry is bounded by wall clock as well as by attempt count:
`SETUP_BUDGET_SECONDS` covers the whole setup,
`PULL_BUDGET_SECONDS` carves out the pull phase so a slow registry cannot
starve the retries, and `READY_TIMEOUT_SECONDS` bounds each container attempt.
The background wait step adds a `background-step.sh wait` wall-clock backstop.

Every bound is sized above the measured worst case of the *successful* runs, so
it only ever catches a hang: pulls run p50 292s / p95 478s / max 724s over 112
runs, and a healthy readiness wait maxes out at 157s over 97 runs. An earlier
480s pull budget would have killed 4.5% of runs outright.

**Environment:** requires `SQL_PASSWORD`. Overrides: `SQL_IMAGE`,
`SQL_CONTAINER`, `SETUP_BUDGET_SECONDS` (1200), `PULL_BUDGET_SECONDS` (900),
`READY_TIMEOUT_SECONDS` (240), `MAX_START_ATTEMPTS` (3),
`PROBE_LOGIN_TIMEOUT_SECONDS` (5), `PROBE_INTERVAL_SECONDS` (3).

### start-sql-server-linux.sh
Pulls and starts the Linux x64 SQL Server test container in
`build-template-container.yml` via two subcommands:

```bash
start-sql-server-linux.sh pull
start-sql-server-linux.sh start
```

`pull` retries transient `docker pull` errors within `PULL_BUDGET_SECONDS`
(default 1800s, sized above the slowest healthy MCR pull seen on `Build_Linux`)
and `MAX_PULL_ATTEMPTS` (default 5), bounding each attempt with `run-bounded.sh`,
and pins the pulled image with a stopped `sqlserver-image-hold` container
(`docker create --pull=never`) so intervening `docker-cargo-run.sh` disk-pressure
prunes (`docker image prune -af`) cannot delete it before `start` runs.
If the pin times out, the failure shows the per-command limit and whether a
Docker server version probe responded within the remaining pull budget.
`start` charges preflight file/image/network checks, `docker rm`/`docker run
--pull=never`, liveness checks, and `sqlcmd -b` `SELECT 1` probes against one
absolute `START_BUDGET_SECONDS` deadline, bounds diagnostics and cleanup via
`DIAGNOSTICS_TIMEOUT_SECONDS` and `CLEANUP_TIMEOUT_SECONDS`, and releases
`sqlserver-image-hold` once `sqlserver` is ready (or on failure; `Cleanup Docker
resources` also removes it on early step failures).
Covered by `test_start_sql_server_linux.py`.

### background-step.sh
Runs a command detached from one pipeline step and joins it in a later one:

```bash
background-step.sh start <state-dir> <command> [args...]
background-step.sh wait  <state-dir> <timeout-seconds>
background-step.sh stop  <state-dir>
```

`wait` replays the command's output and exits with its status. The agent parses
`##vso` and `##[error]` lines only from the running step, so commands such as
`task.prependpath` take effect when replayed by `wait`. The timeout counts from
`start` and bounds the command's total runtime, including when it finishes
before `wait`. On timeout, the command's process group is terminated before
`wait` returns. `wait` fails at once if the command exits without recording a
status. `stop` terminates unfinished work without waiting for its deadline;
it is safe when no work was started or the command has already completed.
The command must not depend on a later step's output.

Pipeline jobs use it to overlap infrastructure startup with builds:

- `build-template-container.yml` (Linux x64 PRs) overlaps
  `start-sql-server-linux.sh pull` with `Build in Container`, `Run Clippy`, and
  `Check Format`, joins before `Start SQL Server in Docker`, and stops any
  unfinished pull in `Cleanup Docker resources`.

## Pipeline Integration

These scripts are referenced in the Azure DevOps pipeline template:

```yaml
- task: PowerShell@2
  displayName: 'Generate Certificate for TLS encryption'
  inputs:
    targetType: 'filePath'
    filePath: '.pipeline/scripts/Generate-SqlCertificates.ps1'
    arguments: '-InstanceName "MSSQLSERVER"'

- task: PowerShell@2
  displayName: 'Enable SQL Browser service'
  inputs:
    targetType: 'filePath'
    filePath: '.pipeline/scripts/Enable-SqlBrowser.ps1'
    arguments: '-ServiceName "SQLBrowser"'

- task: PowerShell@2
  displayName: 'Enable Named Pipes and Shared Memory protocols'
  inputs:
    targetType: 'filePath'
    filePath: '.pipeline/scripts/Enable-SqlProtocols.ps1'
    arguments: '-InstanceName "MSSQLSERVER" -SqlVersion "MSSQL17" -RestartService $true'
```

## Prerequisites

- PowerShell with Administrator privileges
- SQL Server installed on the target machine
- Access to Windows registry for protocol configuration

## Error Handling

Both scripts include comprehensive error handling and will:
- Display clear status messages
- Exit with non-zero code on critical failures
- Provide troubleshooting information for common issues
