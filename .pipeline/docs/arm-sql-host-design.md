# ARM Test Stages: On-Demand SQL Server Hosts

## Background

The two ARM64 Linux test stages — `Test_arm64` (glibc) and `Test_alpine_arm64`
(musl) — used to connect to a long-lived SQL Server hosted in Azure Container
Instances. The connection details came from pipeline variables
`$(ACI_SQL_HOST_2022)` and `$(ACI_SQL_PASSWORD)` on port `14333`. The reason
ACI was used: the official `mcr.microsoft.com/mssql/server` image is x64-only,
so ARM agents could not host SQL locally the way the amd64 stages already do
(see `test-matrix-template.yml` and `test-matrix-template-alpine.yml`).

This document describes the replacement design. The shared ACI SQL Server is
gone. Each affected stage now boots its own SQL Server in a docker container
on an x64 1ES agent for the duration of that stage and tears it down when the
ARM tests finish. No new Azure-service dependency is introduced.

## Goals

- Remove the standing dependency on the ACI-hosted SQL Server.
- Boot SQL on-demand inside an existing 1ES pool.
- Cross-pool reachability over the existing shared VNet (private IPv4); no
  public endpoint.
- Reliable teardown including cancellation and test-failure paths.
- A knob to choose between one SQL host per stage (default) and one SQL host
  per matrix entry, for cases where shared SQL state causes test flakes.

## Non-goals

- Rework of the amd64 ARM-stage flows (they already self-host SQL).
- Decommission of the ACI resource itself (operational task).
- Removal of the `ACI_SQL_*` pipeline variable definitions (they may still be
  referenced elsewhere).

## Architecture

For each ARM test stage:

```
InitializeValidation (nonsecret generation ID), then Build          completes
   |
   |                                                       x64 1ES agent
   +---> Sql_Host_<id>  --------------------------------------------+
   |        1. generate job-local SA password                       |
   |        2. boot mcr.microsoft.com/mssql/server                  |
   |        3. probe readiness via sqlcmd                           |
   |        4. publish sql-ready-<id> artifact (contains endpoint)  |
   |        5. poll ADO REST API: encrypt the password to each      |
   |           sql-key-<S> and publish sql-cred-<S>; wait for       |
   |           teardown sentinels                                   |
   |        6. always() docker stop + rm                            |
   |                                                                |
   |                                                       ARM 1ES agent(s)
   +---> Test_*  ---------------------------------------------------+
            (no `dependsOn` on Sql_Host_<id> — runs concurrently)
            1. download Build_Linux_ARM artifact
            2. generate an ephemeral RSA key; publish sql-key-<S>
            3. poll ADO REST API for sql-ready-<id> artifact
            4. download endpoint; poll for sql-cred-<S> and decrypt
               it; set SQL_PASSWORD, DB_HOST, DB_PORT
            5. run docker-cargo-run.sh against $DB_HOST:$DB_PORT
            6. publish junit
            7. always() PublishPipelineArtifact@1
                       artifact = <S>                  ----> releases SQL host

<S> = <sentinelName>-<generation>-<stageAttempt>, the consumer's teardown sentinel
```

### Why no `dependsOn` between SQL host and test job?

ADO will not start a `dependsOn`-linked job until its upstream job
*completes*, even when only output variables are referenced. If the test job
declared `dependsOn: Sql_Host_<id>`, the SQL host would have to finish before
the test job started. But the SQL host's job only finishes after the
teardown sentinels are published, which only happens once the tests
*run* — a textbook deadlock. In the original design this manifested as the
SQL host blocking until its `MAX_LIFETIME_MINUTES` cap fired (2 h by
default), at which point the always() teardown step ran, the SQL container
was destroyed, and only then was the test job released — so every test
attempted to connect to a SQL host that had just been torn down and timed
out at the connect.

The fix is symmetric pipeline-artifact sentinels in both directions, with no
ADO dependency between the jobs:

| Direction | Artifact name              | Producer side                       | Consumer side                                |
|-----------|----------------------------|-------------------------------------|----------------------------------------------|
| host→test | `sql-ready-<instanceId>-<generation>-<stageAttempt>`   | `PublishPipelineArtifact@1` after `start.sh` | `poll-for-endpoint.sh` at start of test job  |
| test→host | `sql-key-<S>` (consumer public key)  | `poll-for-endpoint.sh` before polling for the endpoint | `wait-for-teardown.sh` poll loop in SQL host |
| host→test | `sql-cred-<S>` (encrypted password)  | `wait-for-teardown.sh` once `sql-key-<S>` appears | `poll-for-endpoint.sh` after the endpoint |
| test→host | `<S>` = `<sentinelName>-<generation>-<stageAttempt>` (per matrix entry) | `PublishPipelineArtifact@1` always() at end of test job | `wait-for-teardown.sh` poll loop in SQL host |

Both jobs are queued at the start of the stage and run concurrently. The
test job's first SQL-touching step blocks on the `sql-ready` sentinel; the
SQL host's wait step blocks on the teardown sentinels.

Every rendezvous artifact name is suffixed with `$(SQL_CREDENTIAL_GENERATION)-$(System.StageAttempt)` (see
the *Rerun safety* property below), so a stage rerun forms a fresh, isolated
handshake instead of colliding with the previous attempt's artifacts.

### SA password key exchange

`generate-sql-password-template.yml` produces a job-scoped random password and
is fine for the amd64 stages where SQL Server and the test runner share a job.
In the cross-pool ARM design, the SQL host job and its consumers must agree on
that password without a shared secret. Azure Pipelines withholds secret
variables, including secret output variables, from fork PR builds, so secrets
cannot cross a job boundary. Build IDs and collection IDs are visible to fork
authors, so a password derived from them is not secret. Pipeline artifacts are
readable by anyone with build read access, so they never carry plaintext
credentials.

Instead, each consumer receives the host's job-local password through a
per-consumer public-key exchange over pipeline artifacts:

1. The SQL host generates its SA password with
   `generate-sql-password-template.yml`. It never leaves the host job in
   plaintext.
2. Each consumer creates an ephemeral RSA-3072 key before polling for the
   endpoint and publishes the SPKI public key as `sql-key-<S>/key.pem`, where
   `<S>` is the consumer's own teardown sentinel name. The Bash poller writes
   the private key under a `umask 077` temporary directory that it removes on
   exit. The PowerShell poller keeps it in memory.
3. `wait-for-teardown.sh` downloads each active consumer's `sql-key-<S>`, requires an
   RSA key of at least 3072 bits, encrypts the password with RSA-OAEP
   (SHA-256, MGF1 SHA-256), and publishes the ciphertext as
   `sql-cred-<S>/credential.bin`. Each key is served at most once. The host
   warns about and skips an unusable key, then keeps waiting for teardown
   sentinels so that cleanup still runs.
4. After it accepts the endpoint, the consumer polls for `sql-cred-<S>` for up
   to `CREDENTIAL_WAIT_SECONDS` (default 600), decrypts it, and requires
   `^Aa1![A-Za-z0-9]{22}$`. Only then does it set the job-local secret
   `SQL_PASSWORD`, the `SQL_PASSWORD_GENERATED` marker, `DB_HOST`, and
   `DB_PORT`.

The private key never leaves the consumer step, and only ciphertext reaches an
artifact. Decryption or validation failures fail the consumer without
exposing the endpoint. A key artifact published early by someone else makes
the consumer's own upload of that name fail, so the exchange fails closed. The
trust boundary matches the existing endpoint artifact: anyone who can write
artifacts to this build can already redirect consumers.

`InitializeValidation` runs on the utility pool for normal PR and CI
validation. Its `Initialize` job first checks PR duplicates; CI emits an
explicit false decision without a lookup. Confirmed duplicates skip validation.
Lookup failures retain the full-validation fallback. Fuzz-only and
long-haul-only runs bypass initialization. A separate `GenerateSqlCredential`
step emits only the random, nonsecret `SQL_CREDENTIAL_GENERATION` output, which
works in fork builds. RNG failure fails initialization, with no fallback.

`Build`, `Test_arm64`, and `Test_alpine_arm64` depend directly on successful
initialization. SQL hosts, ARM test matrix jobs (including ODBC), and PR-only
Linux and Windows ARM build consumers map only the generation through
`stageDependencies.InitializeValidation.Initialize.outputs[...]`. No test job
depends on completion of its SQL host.

Consuming-stage retries reuse the original generation, and the new stage
attempt boots a new host with a new password. Every artifact name includes the
generation and stage attempt, and both endpoint readers verify the generation
in the payload before continuing, so old endpoints, keys, credentials, and
teardown sentinels cannot be reused.

### Shared TLS cert chain

`mssql.conf` sets `forceencryption = 1`, so SQL Server always presents a
cert during the TDS handshake. In the colocated amd64 design, a single
`scripts/generate_cert.sh` invocation produces the cert that both the SQL
container (mounted at `/etc/ssl/...`) and the test container (installed
via the dockerentry script's `update-ca-certificates`) trust. Connections
go to `sql1` (a docker DNS name in the shared docker network), which is
also a SAN on the cert.

The cross-pool design has two complications:

1. The SQL host and the test agent are different machines, so two
   independent runs of `generate_cert.sh` produce two unrelated CAs.
   The test container's trust store has no knowledge of the cert chain
   the SQL Server is actually presenting.
2. Test clients connect by IP (the SQL host's private VNet IP), not by
   DNS name. The default cert SANs (`sql1`, `localhost`, `127.0.0.1`,
   `::1`) don't cover this.

To fix both:

* `start.sh` resolves its own private IPv4 first, then invokes
  `generate_cert.sh` with `EXTRA_IP_SAN=<that IP>`. The generated cert
  carries the SQL host's IP as a SAN.
* `start.sh` stages `ca.crt` and `mssql.pem` into the `sql-ready` artifact
  alongside `endpoint.txt`. (The CA cert is public-key material; this
  doesn't widen the threat model.)
* `poll-for-endpoint.sh` extracts both files and copies them to
  `Build.SourcesDirectory`. The existing dockerentry scripts then pick
  them up via the `cp ca.crt /usr/local/share/ca-certificates;
  update-ca-certificates` step that already runs.
* The cross-pool test step skips the local `scripts/generate_cert.sh`
  call (it would overwrite the downloaded cert with a useless local one).

### Job topology by mode

| Mode (`sqlInstanceMode`) | SQL host jobs            | Test jobs                                  |
|--------------------------|--------------------------|--------------------------------------------|
| `shared` (default)       | 1 per stage              | 1 strategy-matrix job over all targets     |
| `per-job`                | 1 per matrix target      | 1 standalone job per matrix target         |

Both modes are produced from the same `targets` parameter list. Shared mode
reconstructs `strategy.matrix` from the list with `${{ each }}`; per-job
mode fans the list out into `(SQL host + test)` job pairs. The `sql-ready`
artifact name carries the instance id (`sql-ready-shared`,
`sql-ready-shared_musl`, or `sql-ready-<target.name>` / `_musl` for per-job)
so the test side polls for the right sentinel.

### Readiness signalling (start)

1. `start.sh` runs the SQL container with `-p ${SQL_HOST_PORT}:1433` (default
   `14333` to dodge NRMS baseline rules that single out 1433).
2. `start.sh` execs `sqlcmd -Q "SELECT 1"` inside the container in a retry
   loop (default deadline 180 s).
3. On success, `start.sh` writes `${BUILD_ARTIFACTSTAGINGDIRECTORY}/sql-endpoint-${INSTANCE_ID}/endpoint.txt`
   containing a single line `IP PORT DEADLINE_EPOCH GENERATION`. The deadline is the
   wall-clock UTC epoch second past which `wait-for-teardown.sh` will give
   up and let `teardown.sh` destroy the container.
4. The next YAML step is a `PublishPipelineArtifact@1` that publishes that
   directory under `sql-ready-<instanceId>-<generation>-<stageAttempt>`.
5. The test job's `poll-for-endpoint.sh` polls
   `GET .../_apis/build/builds/{Build.BuildId}/artifacts?api-version=7.1`
   until that artifact appears, downloads its zip (with retry), extracts
   `endpoint.txt` using `python3 -m zipfile -e` (no `unzip` dependency),
   refuses to proceed if the embedded deadline leaves less than
   `MIN_HOST_LIFE_REMAINING_SECONDS` (default 5 min) of host life — that
   case usually means the SQL host hit its lifetime cap while the test
   job was queued — and otherwise waits for and decrypts `sql-cred-<S>` (see
   *SA password key exchange*) before setting `SQL_PASSWORD`, `DB_HOST`, and
   `DB_PORT`. It rechecks the remaining host lifetime after the credential wait
   and rejects the endpoint if it has fallen below the same threshold.

If the readiness probe fails, `start.sh` exits non-zero, the publish step
is skipped, and the test job's poll script will time out at its
`MAX_WAIT_SECONDS` cap (default 60 min) and fail with a clear error.

### Shutdown signalling (release)

Each test job has a final `condition: always()` step that publishes a
pipeline artifact whose name is the agreed-upon "teardown sentinel" for
that SQL instance. `always()` causes the publish step to run on success,
failure, and cancellation, so the SQL host is released regardless of test
outcome.

The SQL host job, after publishing the `sql-ready` artifact, runs
`wait-for-teardown.sh`, which polls both the build's artifacts and timeline:

```
GET {System.CollectionUri}/{System.TeamProject}
    /_apis/build/builds/{Build.BuildId}/artifacts?api-version=7.1
GET {System.CollectionUri}/{System.TeamProject}
    /_apis/build/builds/{Build.BuildId}/timeline?api-version=7.1
```

every `POLL_INTERVAL_SECONDS` (default 15 s), authenticated with
`$(System.AccessToken)`. `EXPECTED_CONSUMERS` maps each sentinel base name to
its stage-relative job timeline identifier; matrix legs include their matrix
key. On reruns, completed successful or skipped jobs from earlier attempts are
ignored, while prior failures are awaited for their new attempt. The host
returns successfully only after every active consumer succeeds and publishes
the current-attempt sentinel. Any active consumer failure or timeout fails the
host job, causing Azure Pipelines' **Rerun failed jobs** to restart it along
with the failed consumer.

A `MAX_LIFETIME_SECONDS` cap (default 7200 = 120 min) fails the host if a
dependent job does not finish, allowing the always-run teardown to release the
SQL container while keeping the validation result unsuccessful. The ADO
`timeoutInMinutes` for the SQL host job is a separate hard ceiling so a
misbehaving watcher cannot pin a 1ES VM.

### Sequence diagram (shared mode)

```
ARM job(s)                        Sql_Host (x64)                 ADO Pipelines
    | (start at the same time)         |                                |
    | (download Build artifact)        | generate job-local password    |
    | generate RSA key; publish sql-key-<S> ---------------------------->|
    | poll-for-endpoint.sh: GET /artifacts                              |
    |  (artifact missing — backoff)    | start.sh: docker run           |
    |                                  | start.sh: probe sqlcmd         |
    |                                  | start.sh: write endpoint.txt   |
    |                                  | PublishPipelineArtifact ------>|
    |                                  |   sql-ready-shared             |
    |                                  | wait-for-teardown.sh: poll     |
    |                                  |   sees sql-key-<S> <-----------|
    |                                  |   publish sql-cred-<S> ------->|
    | poll-for-endpoint.sh: GET /artifacts (sees sql-ready-shared) <----|
    | download endpoint; poll and decrypt sql-cred-<S> <----------------|
    | set SQL_PASSWORD, DB_HOST, DB_PORT                                |
    | run tests against $DB_HOST:$DB_PORT                               |
    | always(): publish "Ubuntu22" artifact ---------------------------->|
    | always(): publish "Alpine3_18" artifact -------------------------->|
    |  ...                             | wait-for-teardown.sh: poll     |
    |                                  |   sees all expected sentinels  |
    |                                  | teardown.sh always()           |
    |                                  | docker stop / rm -------------->|
```

## Configuration surface

Pipeline parameters, defined on the entry pipelines
(`.pipeline/validation-pipeline.yml` for PR/dev and
`.pipeline/validation-pipeline-ci.yml` for GitHub `main`) and threaded through
`.pipeline/templates/validation-stages.yml`:

```yaml
- name: sqlInstanceMode
  type: string
  values: [shared, per-job]
  default: shared

- name: sqlImageTag
  type: string
  default: '2025-latest'
```

Both flow through to `templates/test-matrix-template-arm64.yml` and
`templates/test-matrix-template-alpine_arm64.yml`. `maxLifetimeMinutes`
defaults to 120 inside `templates/sql-host-template.yml`; promote it to a
pipeline parameter if a use case appears.

## PR vs merge coverage

Because the SQL host is now booted on-demand (no static ACI IP to contend
for), ARM64 integration tests can run on pull requests. Rather than a
separate ARM test stage, PR coverage is folded into the existing
`Build_Linux_ARM` job: it connects cross-pool to an on-demand SQL host booted
inside the **Build** stage (`Sql_Host_build_arm`), so the ARM64 build's own
test pass exercises the full integration suite instead of skipping it. The
full multi-distro ARM test matrices still run on merge.

| Coverage                          | Trigger        | Where                                       |
|-----------------------------------|----------------|---------------------------------------------|
| `Build_Linux_ARM` integration pass | PR             | Build stage, vs `Sql_Host_build_arm`        |
| `Test_arm64`                      | non-PR (merge) | full glibc matrix (7 distros)               |
| `Test_alpine_arm64`               | non-PR (merge) | musl matrix (Alpine 3.18, 3.21)             |

`Sql_Host_build_arm` is a PR-only instance of `sql-host-template.yml` added to
the Build stage (`jobCondition: and(not(canceled()), eq(Build.Reason,
'PullRequest'))`). The cancellation guard stops the host when the run is
cancelled without suppressing it after unrelated failures. It runs concurrently
with `Build_Linux_ARM` (no `dependsOn`) and the two rendezvous via the same
`sql-ready-build_arm` / `build_arm` sentinel pair used by the test stages. On
merge the host job is skipped and the ARM build's test pass does not run (its
steps are PR-gated), so no x64 agent is idled.

Python integration tests stay `--skip-integration` on ARM: the Python test
harness builds `Server={host}` with no port, so it cannot target the SQL
host's non-1433 port without a test-source change. The substantive ARM PR
coverage is the Rust integration suite.

## Files

| Path                                                          | Role                                                           |
|---------------------------------------------------------------|----------------------------------------------------------------|
| `.pipeline/templates/sql-host-template.yml`                   | Job template for the on-demand SQL host.                       |
| `.pipeline/scripts/sql-host/generate-credential-generation.py` | Generate the nonsecret generation ID in `InitializeValidation`. |
| `.pipeline/scripts/sql-host/start.sh`                         | Boot SQL container, probe readiness, stage endpoint payload.   |
| `.pipeline/scripts/sql-host/poll-for-endpoint.sh`, `Wait-ForSqlEndpoint.ps1` | Test-side: publish the public key, poll for the sql-ready artifact, decrypt the credential, set SQL_PASSWORD/DB_HOST/DB_PORT. |
| `.pipeline/scripts/sql-host/wait-for-teardown.sh`             | SQL-host-side: serve encrypted credentials, poll ADO REST for teardown sentinels. |
| `.pipeline/scripts/sql-host/teardown.sh`                      | Idempotent docker cleanup for `always()` step.                 |
| `.pipeline/templates/test-matrix-template-arm64.yml`          | Refactored; targets list + sqlInstanceMode; consumes endpoint. |
| `.pipeline/templates/test-matrix-template-alpine_arm64.yml`   | Same refactor for the musl/alpine flow.                        |
| `.pipeline/templates/validation-stages.yml`                   | Converts ARM stage matrices into `targets` lists; threads `sqlInstanceMode` / `sqlImageTag`; adds PR-only `Sql_Host_build_arm` to the Build stage. |
| `.pipeline/templates/build-template-container.yml`           | ARM64 branch: poll the cross-pool endpoint and credential, run the integration suite against it, publish the `build_arm` teardown sentinel. x64 retains job-local generation. |
| `.pipeline/validation-pipeline.yml`, `.pipeline/validation-pipeline-ci.yml` | Add `sqlInstanceMode`, `sqlImageTag` and `armSql` parameters and pass them to `validation-stages.yml`. |
| `.pipeline/scripts/probe-sql-capabilities.sh`                 | Probe the local ARM SQL container and publish `DB_CAPABILITIES`. |
| `.pipeline/scripts/check-capability-skips.py`, `.pipeline/arm-capability-skips.txt` | Fail on a skip outside the allow-list; publish skip counts.    |

The amd64 templates and `sql-setup-template.yml` are intentionally left
unchanged.

## Linux ARM local SQL (`armSql: local-sqldb`)

`Build_Linux_ARM` can run its PR test pass against a container on its own agent
instead of the cross-pool `build_arm` host. The `armSql` parameter (entry
pipelines, `validation-stages.yml`, `build-template-container.yml`) selects it:

| `armSql`            | Linux ARM SQL                                  | `build_arm` consumers                   |
|---------------------|------------------------------------------------|-----------------------------------------|
| `remote` (default)  | cross-pool x64 host, key exchange, sentinel    | `Build_Linux_ARM`, `Build_Windows_Arm`  |
| `local-sqldb`       | local container on the ARM agent               | `Build_Windows_Arm` only                |

Windows ARM always uses the remote host: it cannot run Linux containers. Non-PR
`Test_*_arm64` stages are unchanged.

In `local-sqldb` mode the job reuses the x64 container path: background image
pull, `start-sql-server-linux.sh start` (`SQL_IMAGE` set to the digest-pinned
`mcr.microsoft.com/mssql/azure-sql-db-server`, a multi-arch image with a native
arm64 variant), the `testnet` network and `DB_HOST=sql1`. The poll-for-endpoint,
key-exchange and teardown-sentinel steps are skipped. `ODBC_TEST_DATABASE=master`
is set because the default `tempdb` login fails on this server;
`TRUST_SERVER_CERTIFICATE=true` is kept. The Python step drops
`--skip-integration`, and the msodbcsql parity leg stays x64-only.

### Capability gating

The reduced server lacks features full SQL Server has. After the container is
ready, `probe-sql-capabilities.sh` runs real statements against it and sets
`DB_CAPABILITIES` to the **missing** capabilities. A job that never sets it (all
x64, Windows and macOS jobs) runs every test as before.

| Capability                 | Missing means                                              |
|----------------------------|------------------------------------------------------------|
| `use_database`             | `USE <other db>` fails (40508)                             |
| `cross_database_reference` | `otherdb.sys.objects` fails (40515)                        |
| `alter_database`           | `ALTER DATABASE ... SET SINGLE_USER` fails (5008)          |
| `create_schema`            | `CREATE SCHEMA` fails (15247)                              |
| `login_system_db`          | login with `tempdb`/`msdb` as initial database fails (18456) |
| `system_dbs_listed`        | `sys.databases` omits tempdb/model/msdb                    |
| `alias_type_names`         | alias-typed columns are described with the base type name  |
| `utf8_binary_fetch`        | a JSON value's length is declared, not streamed (PLP unknown length) |

The last two are server behaviour, not a failing statement; the probe keys them
on `EngineEdition` 5. A test skips only when its capability is listed. An unknown
name fails the test or the run, a connection or query error is never a skip, and
a skip on a job whose list is empty is an error.

- Rust: `capability_missing()` in `mssql-tds/tests/common` and `mssql-rs/tests/common`.
- C++ ODBC e2e: `REQUIRE_CAPABILITY()` in `odbc_test_fixture.h`.
- Python: `@pytest.mark.requires_capability(...)` and `require_capability()` in `conftest.py`.

Every skip appends `<capability> <suite>::<test>` to `DB_CAPABILITY_SKIP_LOG`.
`check-capability-skips.py` fails the job on a skip missing from
`.pipeline/arm-capability-skips.txt` (or on any skip when nothing is declared
missing), and the per-capability counts are published as the
`capability-skips-*` artifact. Add an entry to the allow-list only together with
the gate that needs it. Setup-only failures are fixed instead of gated (for
example `test_data_classification_live` connects with its database rather than
issuing `USE tempdb`).

## Reliability properties

- **Rerun safety (attempt namespacing).** Every rendezvous artifact name —
  `sql-ready-<instanceId>` and each teardown sentinel — is suffixed with
  `$(SQL_CREDENTIAL_GENERATION)-$(System.StageAttempt)`. Pipeline artifacts are build-scoped and immutable,
  so without this a stage rerun would (a) fail `PublishPipelineArtifact@1` with
  "artifact already exists" from the prior attempt, and (b) risk the test side
  reading a stale endpoint. Because the SQL host and its test consumers live in
  the same stage, they observe the same `System.StageAttempt` and rendezvous
  only within their attempt; the previous attempt's artifacts are inert.
  (Publishers append the suffix inline; `wait-for-teardown.sh` appends the same
  value via `SENTINEL_SUFFIX`.) On **Rerun failed jobs**, the host compares job
  completion times against the current timeline stage's start time to ignore
  prior successes. Stage and job attempt counters are independent.
- **No deadlock.** Symmetric pipeline-artifact sentinels with no ADO
  `dependsOn` between SQL host and test jobs. Either side can be late and
  the other side polls until it appears.
- **Stale-endpoint guard.** The `sql-ready` artifact carries the SQL
  host's lifetime deadline. A late-queued test job that finds an
  about-to-expire endpoint fails fast rather than connecting to a host
  that is about to be torn down (the failure mode of the original design).
- **Readiness gate is on the test side.** The test job's first SQL-touching
  step blocks until the `sql-ready` artifact is published (which only
  happens after `start.sh`'s sqlcmd probe succeeds).
- **Teardown signal is `always()` on the test side.** Cancellation and
  failure paths still publish the sentinel.
- **Cleanup is `always()` on the SQL side and idempotent.** Cleans up even
  when the watcher fails a dependent job or hits its timeout cap.
- **Hard timeout.** `MAX_LIFETIME_SECONDS` plus the ADO job-level
  `timeoutInMinutes` together cap the SQL host's lifetime.
- **No new Azure resources.** Uses pipeline artifacts, the ADO REST API,
  `System.AccessToken`, the existing 1ES pools, and the existing
  `mcr.microsoft.com/mssql/server` image.

## Open assumptions

- The key exchange requires live Azure Pipelines validation, including a fork
  PR build. Local executable tests and YAML graph assertions use a fake artifact
  store, so they do not prove that `##vso[artifact.upload]` works in fork
  builds, that artifact `downloadUrl` zips are readable with
  `System.AccessToken` and rooted at the artifact name, or that the agent
  finishes asynchronous uploads while the host step keeps polling. Validate
  normal and fork PR paths, CI, both SQL-host cardinality modes, Linux and
  Windows consumers, and a consuming-stage retry before marking the PR ready.
  Do not manually queue a full PR matrix as a CI run.
- Cross-pool reachability within both pool sets: `RUST-X64-WUS3` (x64) to
  `RUST-ARM64-WUS3` (ARM), and `RUST-PUBLIC-X64-WUS3` (x64) to
  `RUST-PUBLIC-ARM64-WUS3` (ARM), on the SQL host's private IPv4 and the
  published port. Confirmed at design time; a connectivity regression here
  would surface as `poll-for-endpoint.sh` succeeds (the test job sees the
  endpoint) but the subsequent test connect times out.
- `mcr.microsoft.com/mssql/server:<sqlImageTag>` ships
  `/opt/mssql-tools18/bin/sqlcmd`, which `start.sh` uses for the readiness
  probe. The current default tag (`2025-latest`) does.
- The Azure Linux image used by the x64 SQL host (`RUST-AZL3`) provides
  `curl` and `docker`. The latter is enforced by `DockerInstaller@0` and
  `install-host-dependency.yaml`; the former is standard in the image.
  The image also ships `net-tools` and `iproute`, but `net-tools`' `hostname`
  has no `-I` flag and exits 3 on it, so `start.sh` relies on the `ip(8)`
  fallback to advertise the agent's private IPv4.
- Both ARM and x64 1ES pool agents have `python3` (JSON parsing and zip
  extraction) and `openssl` (key generation, encryption, and decryption)
  available. Both are standard in the Azure Linux images; the scripts fail
  with a clear error when `openssl` is missing.
- **Rerun granularity.** Attempt namespacing keeps **Rerun stage** clean.
  **Rerun failed jobs** is also supported: timeline state distinguishes earlier
  successful consumers from failed consumers being rerun, and the host mirrors
  failures so it is included in the retry. Validate both paths with a live ADO
  run because local tests cannot fully emulate Azure Pipelines retry timelines.

## Operational notes

- To diagnose a stuck SQL host, look at the `Serve SQL credentials and monitor
  dependent jobs` step's logs — it lists jobs still running or missing their
  sentinel and warns about any rejected `sql-key-*` artifact.
  Cross-reference against the test job's `Publish teardown sentinel` step
  to see whether a particular matrix entry never published.
- To diagnose a stuck test job, look at the `Wait for SQL host endpoint and
  credential` step — it prints remaining wait time every poll. If it never
  finds the endpoint, check whether the SQL host job published it (look at
  the SQL host's own timeline). If it never finds `sql-cred-<S>`, check the
  SQL host's serving step for a warning about `sql-key-<S>`.
- To force shutdown of a stuck SQL host without cancelling the build,
  manually publish a pipeline artifact with the missing sentinel name from
  any other job in the same build.
- To switch a build to per-job SQL isolation, queue with
  `sqlInstanceMode = per-job`. Cost: N additional x64 agents per stage
  (where N is matrix size).
