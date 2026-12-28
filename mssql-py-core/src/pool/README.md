# Async pool foundation: contributor context

Start here when reading the private Rust/Tokio pool manager and SQL checkout
implementation. The internal Python adapter in
[async_pool.rs](../async_pool.rs) connects them to AQE for opt-in SQL-password,
managed identity, client-secret service principal and caller-owned
`token_provider` pooling. It exposes no Deadpool objects or caller-supplied keys.
For a `token_provider`, the same private boundary resolves one opaque token per
logical connect and freezes it into a key/open specification. Raw token and
default credential pooling remain gated.
Explicit awaited release implements return-to-pool cleanup. The A1
Deadpool experiment in [fit.rs](fit.rs) is test-only, not a production pool or
evidence of live SQL reuse.

The [pool design](../../../docs/async-connection-pooling-mssql-rs.md) defines
behavior; the [slot adaptation](../../../docs/async-pool-core-build-vs-reuse.md#51-slot-based-integration)
defines the Deadpool boundary. This guide maps those contracts to code, not a
second specification.

For the compiled manager and slot lifecycle, see the
[lifecycle implementation](../../../docs/async-connection-pooling-mssql-rs.md#103-a2-compiled-lifecycle).
For native SQL initialization and reuse, see
[private SQL checkout](../../../docs/async-connection-pooling-mssql-rs.md#104-a3-private-sql-checkout).

## Module boundaries

[async_pool.rs](../async_pool.rs) adapts asyncio/PyO3 futures, loop ownership and
Python result delivery to the private Rust/Tokio pool in this directory.
[async_session.rs](../async_session.rs) coordinates one logical AQE connection:
cursor claims, tracked operations, cancellation and close. In contrast,
[session.rs](session.rs) initializes/resets physical TDS sessions and owns their
pool leases and return/discard cleanup. Logical state is new for each checkout;
physical sessions may be reused. This pool is async-only; synchronous connection
management is separate.

[async_pool/tests.rs](../async_pool/tests.rs) is compiled only through
`#[cfg(test)] mod tests` and contains regression tests, not production behavior.

## Type map

| Contract | Responsibility and boundary |
|---|---|
| `PoolConfig` in [config.rs](config.rs) | Validated per-key capacity and queue limits, idle policy and separate acquisition/cleanup/shutdown budgets. Builders return updated settings; they do not reconfigure a running manager. |
| `AcquireControl` in [control.rs](control.rs) | One caller-owned absolute deadline and cancellation token shared across acquisition stages. It drops interrupted work, but does not supervise detached work or cancel TDS/Python operations for their owners. |
| `AcquireStage` in [error.rs](error.rs) | Identifies where acquisition timed out; changing stages does not start a new budget. |
| `PoolKey` in [connection.rs](connection.rs) | Opaque fingerprint that partitions reuse. Exact-token keys also carry a private non-token family fingerprint indexed separately by the manager, so stable-key admission does no rotation scan and exact admission examines only its family. Raw connection strings and tokens never enter this type. |
| `PreparedSqlConnection` in [connection_key.rs](../connection_key.rs) | Private Rust key authority above the scheduler for SQL password, system- or user-assigned managed identity, trusted-tenant client-secret service principal and already-resolved exact tokens. It freezes native endpoint policy and pairs a process-private HMAC key/authentication binding with the same immutable `ConnectSpec`. Consumed internally, never exported as a Python key. |
| `AuthBinding` in [connection.rs](connection.rs) | Separate opaque identity/credential-version fingerprint expected for a physical open. Equality is not proof of a real login principal. |
| `RecoveryAuth` / `OperationAuth` in [auth.rs](auth.rs) | Per-physical-context weak TDS callback and caller-owned strong operation scope. The scope owns the trusted binding reader and checks it at activation, before/after token acquisition, on each tracked-work poll and at completion. The current-loop adapter validates Azure Public authority/tenant/resource and captures expiry per login attempt. Completion checks UTC/monotonic margin. No Python references survive in the inactive callback. |
| `TokenExpiry`, `TokenValidity` and `AuthMetadata` in [connection.rs](connection.rs) | Distinguish non-token authentication, known validity and unavailable exact-token expiry. Known validity keeps independent minimum UTC and monotonic bounds when metadata is merged; it does not refresh credentials. |
| `ConnectSpec` in [connection.rs](connection.rs) | Immutable per-call effective options, authentication mode and expected binding. Native checkout validates SQL password, a trusted system- or user-assigned managed-identity selector, a trusted-tenant client-secret service principal (client UUID and non-empty secret), or a frozen exact token before reservation. It rechecks known exact-token validity immediately before physical open; a caller-owned `token_provider` is the only admitted exact-token source. Recovery uses the effective retry settings for every stable-binding mode; an exact token requires `connect_retry_count=0`, so its sessions are never recovered under another token. |
| `ConnectionFactory` in [connection.rs](connection.rs) | Object-safe physical-open interface receiving the current call's specification and TDS cancellation handle explicitly. |
| `SqlConnectionFactory` in [connection.rs](connection.rs) | Opens a SQL-password connection through `TdsConnectionProvider::create_client` using the current call's specification. After successful login, returns the expected binding and non-token authentication metadata. |
| `ExactTokenConnectionFactory` in [connection.rs](connection.rs) | Opens only from the token already frozen into the current call's specification and reports its known-or-unknown expiry metadata. It has no provider callback or transparent recovery path. |
| `OpenedConnection` in [connection.rs](connection.rs) | Owns one `TdsClient` and its authentication metadata by value. `into_parts()` moves both to the next owner; no shared raw-client owner escapes this handoff. |
| `Isolation` in [session.rs](session.rs) | Selects one concrete transaction isolation SET; rejects `NoChange` before checkout. |
| `AsyncPoolManager::acquire` in [session.rs](session.rs) | Validates pooled options, reserves a Deadpool slot, initializes a fresh connection or resets a cached candidate, and publishes only after authentication checks and fully drained, quiescent initialization. |
| `PoolLease` in [session.rs](session.rs) | Uniquely owns the client and capacity guard. Client access is borrowed from the lease; Drop discards rather than returning a reusable session. |
| `PoolLease::run` in [session.rs](session.rs) | Supplies TDS execution options carrying cancellation and the remaining command budget, rounded up to whole seconds under the original absolute timer. Retains the same slot through recovery and execution. Untimed commands use connection timeout only for recovery. Successful work and TDS-synchronized SQL-server errors may retain a live client; all other execution errors irreversibly mark discard, even without a cached dead flag or open-batch marker. |
| `PoolLease::activate_auth` / `run_authenticated` in [session.rs](session.rs) | Activate the leased physical context's callback with the current-loop adapter and trusted binding reader, then own that scope through tracked work. Reject a scope from another physical context. Check binding before resuming work and before publication, and record successful recovery expiry. A command deadline is optional; cancellation and runtime checks are not. `complete_auth` is the shared completion step: AQE calls it when an operation releases its access, `run_authenticated` after its work. |
| `OperationAccess` in [async_handle.rs](../async_handle.rs) | AQE's exclusive client access for one claimed operation. For a pooled lease it activates the operation's credential scope, completes it on release and retires the logical connection when the client is known dead or recovery failed or was refused. |
| `PoolLease::release` / `release_with_deadline` in [session.rs](session.rs) | Drain before residual rollback under one capped cleanup deadline, then atomically return only a quiescent client to its accepting generation. AQE separates `prepare_release` from synchronous `finish_release` so logical cancellation, final return and close publication share one lock. Cancellation or failure discards before slot return. |
| `PoolResult`, `PoolError` and `OpenError` in [error.rs](error.rs) | Typed outcomes, including preserved TDS/provider causes. Routine `Display`/`Debug` excludes source messages; the native adapter maps DB-API errors and pool reasons. |

`max_waiting = None` means unlimited waiting; a configured limit is positive and
counts queued requests, not assigned grants. The timeout budgets are required
inputs. Zero idle timeout is allowed and means expiry at the next lazy prune,
not a background cleanup task.

## How the contracts fit

Native SQL checkout is implemented within the private manager. The native
adapter stores its lease in `ConnHandle::Pooled` behind the existing revocable
logical ownership barrier:

```text
Caller adapter
  |-- PoolConfig + PoolKey --> per-key slot admission (private manager)
  |-- AcquireControl -------> one deadline/cancellation across stages
  `-- ConnectSpec + Isolation --> AsyncPoolManager::acquire
                                   |-- validate pooled options before admission
                                   |-- reserve a Deadpool slot
                                   |-- cached: reset + isolation SET + ACK + drain
                                   |-- fresh: factory open + isolation SET + drain
                                   `--> PoolLease (client and capacity guard)
```

A reserved acquisition guard must own its capacity slot before
physical opening/reset begins. Per-call options stay explicit rather than
being installed as shared "current request" state on the factory or scheduler.
Failed cached candidates are discarded. Retries are bounded by the initial
candidate count and rejoin FIFO with the original deadline and cancellation
token; the final replacement can retain its empty reservation for one fresh open.

Rust's [key authority](../connection_key.rs) owns SQL-auth key construction; the
[Python integration design](../../../docs/async-connection-pooling-mssql-python-integration.md)
defines parser/adaptation compatibility, logical connection/cursor ownership and
result delivery.

## Pooled key preparation

The private entry point accepts only the 21 canonical context fields currently
produced by Python's connection-string adaptation and login-timeout argument.
It rejects unknown fields, raw token/factory/attribute hooks, trusted authentication,
invalid types and unsigned/range violations. A `token_provider` is never an
option field; it arrives as a separate connect argument. It reuses native authentication,
enum and context validation rather than adding a connection-string parser.

| Classification | Effective settings |
|---|---|
| Partition | Endpoint/instance, database, exact SQL principal/password, application name/intent, TLS/trust/certificate/SPN, packet size, IP preference, keep-alive, login timeout and recovery count/interval |
| Equivalent | Canonical adapted inputs independent of dictionary order, accepted enum casing/defaults, implicit/explicit SQL password and Trusted_Connection=No, inherited MSF matching an explicit effective value |
| Rust ODBC behavior | PacketSize=0/omission uses TDS default 8000; nonzero sizes clamp to 512-32768. Unknown IP preference resolves to IPv4First. Keep-alive inputs have already been converted to milliseconds by the existing Python adapter |
| Fixed native defaults | Workstation, language, library/version and User-Agent are taken from the prepared native context, not guessed by Python |
| Rejected | Unsupported fields and authentication modes; no arbitrary key, raw token or attrs_before seam |

Structured serialization is versioned and preserves empty strings, Unicode and
field boundaries. The whole descriptor and the separate principal/credential
binding are HMAC-SHA256 fingerprints with domain separation and one private
random process key. Cryptography reuses TDS's approved native providers
(Windows CNG, Apple native crypto and OpenSSL), not a new crypto implementation.
Routine diagnostics redact both prepared objects and opaque fingerprints.

No lease settings are accepted by this physical-spec seam. Native checkout
applies requested isolation and creates fresh logical settings. Recovery values
remain in the fingerprint, so pooled sessions are reused only with the same
effective count and interval. The native AQE adapter validates them like the key
preparation (count 0-255, interval 1-60 seconds) and keeps the direct defaults
(count 1, interval 10) when they are omitted for the stable-binding modes; zero
disables recovery. A `token_provider` connection is an exact-token source and
never recovers: an omitted count is zero for it. Because
omission enables recovery, a client-secret service principal's secret is kept
for the borrow by default; `connect_retry_count=0` restores connect-only
retention. See [pooled session recovery](#pooled-session-recovery). Managed identity uses the same physical-option classification with the identity
binding in place of the SQL principal; see
[authentication rollout](#authentication-rollout-boundary). Public API rollout
and other authentication modes remain separate work.

The exact-token foundation accepts one already-resolved opaque token,
fingerprints it with a process-keyed domain-separated HMAC, and installs that
same token in the miss specification. It never parses token contents. Provider
expiry is kept as known metadata; an absent or `None` expiry remains explicitly
unknown. Known and unknown forms use separate keys. Equal token bytes with
different known expiry share a key, so checkout verifies the request's own
expiry at admission, before retiring family generations or queueing, and again
before taking each cached client; an expired request fails without consuming
idle clients. Rotation admits at most one settled generation per effective
connection family; busy generations remain tracked until they settle and are
pruned on a later family admission or normal idle maintenance. Unsupported
nondefault login features fail preparation unless their effective values are
part of the canonical descriptor. Admission detaches a retired generation's
idle clients into a manager-owned retirement queue instead of destroying them,
so the rotating acquisition does not wait for old-token clients to close. No
task or blocking-pool work is spawned: later callers destroy queued generations
synchronously, off-lock, through the same retirement path as idle pruning. Each
admission and each slot return drains at most one queued generation (one key's
idle clients, the work a selected-key prune already does); a waiter blocked on a
queued generation's barrier destroys that generation itself; `disable()` and
`shutdown()` drain the rest, and shutdown reports `ShutdownTimeout` rather than
success if that disposal overruns its budget. Until destroyed, the candidate
stays in its per-key scheduler with an armed retirement, so same-key callers
retain that generation's close signal, bounded FIFO and queue limit, and
shutdown waits for it through the same per-key retirement count. The draining
caller then removes the empty key only when no waiter claimed it.

A rotation family groups exact tokens by physical settings, not by credential
source, and keeps one settled key. Callers that share one pool across several
token identities with identical settings retire each other's idle clients, so
sequential checkouts miss even when no token rotated. Tokens are never reused
across keys. Use a separate pool per identity; a bounded multi-key family may
follow if shared pools need it.

With a `token_provider`, `prepare_exact_token_context` validates the adapted
options before the provider is awaited or any socket opens: the provider must be
the only authentication source (no Authentication, UID, PWD, trusted connection,
raw token, token factory or managed identity binding arguments), recovery count
must be zero (the adapter supplies zero when it is omitted), and the context must
already pass native preparation. Only after
that does the adapter resolve the token and call
`prepare_exact_token_connection`, which repeats the same checks.

The native async adapter resolves omitted/zero packet size to 4096 before this
private Rust-ODBC-aligned preparation. It rejects out-of-range values rather than
using the legacy direct adapter's fallback. A physical factory consumes the
prepared context, never reconstructing it through direct adaptation after keying.

Run the real consumer-parser contract with the active Python environment:

```text
python -m pip install --upgrade -r mssql-py-core/tests/requirements-pool-key.txt
python .pipeline/scripts/run-sql-pool-keys.py
```

For a source consumer, build its native bindings first and make that checkout
importable in this Python environment. The runner preserves its import paths in
the embedded interpreter, fetches locked Cargo dependencies before the frozen
test run, runs the normally ignored parser test explicitly, and
produces nextest `pool-key`-profile JUnit results. Pass `--llvm-cov` to run
under `cargo llvm-cov` and reuse an instrumented build. Pass `--parser-only`
after the other contracts have already run to avoid running them twice. CI runs
it inside the existing Windows, Linux and macOS build jobs.
On Linux it prepends the active interpreter's `LIBDIR` to `LD_LIBRARY_PATH`
so standalone test executables can load Python. On macOS it defaults an unset
or empty `MACOSX_DEPLOYMENT_TARGET` to 10.15, matching the native TLS minimum;
explicit deployment targets are preserved and remain subject to build validation.
The bridge exists only in Rust tests; it compares private keys without exporting
keys or a production preparation API.
It covers every accepted keyword spelling, canonical adaptation, aliases,
ordering, duplicates, escaping, Unicode and rejection cases.
The test consumer requires 1.18.0 or later, whose parser accepts `APP` and
`Application Name`; both aliases, application-name partitioning and exact-value
semantics are covered. Version 1.17.0 rejected these spellings and is not the
contract targeted by this latest-consumer test. Validate against an installed
release wheel: a source checkout can contain unreleased changes, and a package
mirror can lag behind the public release.
Version 1.19.0 accepts `VectorTypeSupport` in the connection-string parser but
rejects it during strict async adaptation. The contract covers that exact
rejection, including keyword casing, without adding native vector support.
This case applies only when the consumer recognizes the keyword, preserving
compatibility with 1.18.0 and the completeness check for future keywords.

The key-contract checks are separate `pool-key`-profile test steps in those
existing jobs. Their configuration is not proof of passing results. Live-SQL
regression steps remain separate; no key-only test claims pooled acquisition,
SPID reuse or reset.
These steps intentionally test the latest supported consumer release: newly
accepted options or changed private parser contracts fail CI until reconciled,
including on otherwise unrelated Rust PRs. There is no older-version fallback.

## Ownership and cancellation rules

- Never release capacity while the associated client or partial-open future can
  still live. The slot adaptation requires local client destruction before
  returning an empty slot; bare Drop is not successful clean return.
- `PoolLease` Drop destroys the client before releasing capacity.
  macOS Network.framework always force-cancels on Drop, including interrupted
  physical opens; discarded clients cannot keep a deferred graceful drain alive
  after releasing their slot. No pool-specific disposal option is required.
  `return_quiescent()` is test-only fault injection, not a production check-in API.
  Callers use `release()` or pass their original close deadline to
  `release_with_deadline()`. Both cap cleanup at the configured timeout.
  `mark_discard()` is irreversible and must be used after interrupted or
  indeterminate client I/O; later successful draining cannot undo it.
  Marked leases discard locally without protocol cleanup. No release path commits
  or requires graceful logout; errors and timeouts discard synchronously.
  Unfinished streamed parameter writes are not quiescent: release reports a
  cleanup error and discards before rollback or capacity return.
- Rust's key authority constructs canonical keys and expected authentication
  bindings for native checkout.
  Native checkout owns pooled-context validation; the AQE adapter validates the
  recovery settings' ranges. Before using a client, checkout checks returned
  metadata for binding equality in every mode. SQL password additionally requires
  non-token metadata. Managed identity and client-secret service principals instead
  require a known token expiry outside the reuse margin and the physical context's
  retained token callback; neither bypasses the binding check.
- Pool initialization/reset uses TDS `initialize_session`, whose private
  per-operation path never reconnects or changes application recovery policy.
  Return drains and rolls back through operations that already never reconnect.
  Recovery is application pre-send work, never a substitute for reset acknowledgement
  or a reason to reconnect during return. AQE borrows through `OperationAccess`, never
  a raw client: a borrow alone does not enforce operation deadlines or discard on abandonment.
- Detached assigned-slot retirement rechecks acceptance and its original
  generation before return. Closure discards cached clients off-lock while
  retaining their capacity and shutdown-settlement accounting.
- `AcquireControl::run` checks interruption before work and again after work
  completes. A completed result is not permission to skip the manager's
  generation/publication check or the AQE close barrier.
- An acquisition cancellation token and a TDS `CancelHandle` serve different
  layers. SQL opening and initialization own operation guards that cancel TDS
  handles on interruption. Parallel TCP attempts are caller-owned and drop
  synchronously before capacity is released. SQL-password result delivery is
  guarded by the native adapter; Python authentication callback integration
  remains outside this slice.
  Operation auth reuses the async
  adapter's tracked Python Task cancellation, late-result suppression and owned
  credential teardown. AQE must still activate scopes and track operation/close
  settlement in its logical ownership layer.
- Normally settled application work disarms its cancellation guard: TDS retains
  a child handle for later result reads and return-time draining. Interrupted or
  abandoned work still cancels its handle and irreversibly discards the lease.
- AQE's logical operation boundary applies the non-server-error discard policy
  for execute, executemany, fetch and result advancement. It does not infer a
  synchronized stream solely from the absence of an open batch.
- Treat fingerprints as opaque input and keep sensitive source messages out of
  routine diagnostics. Authentication adapters must supply verified metadata;
  these types do not authenticate a connection.
- The fit experiment tests the fixed-capacity, non-I/O slot-hook contract.
  Do not assume its accounting remains valid with asynchronous/fallible hooks,
  live resizing or raw library-object access.

## Authentication rollout boundary

Pooled admission supports SQL password, system- or user-assigned managed
identity and client-secret service principal authentication in Azure Public,
and a caller-owned async `token_provider` keyed by its exact token. Raw access
tokens, certificate credentials, ActiveDirectoryDefault, other Entra and trusted
modes stay gated.

For a `token_provider`, `resolve_exact_token_connection` awaits the provider
exactly once per logical connect, before lookup and including on hits, through
the captured caller loop/contextvars and the original acquisition deadline
(`AcquireStage::ResolveToken`). It requests the fixed Azure Public SQL scope
`https://database.windows.net/.default`. No FEDAUTHINFO authority exists before
lookup and custom providers keep their own authority and tenant policy, so the
bridge passes an empty STS URL, which it never forwards to custom providers;
no tenant is invented. The frozen token keys the lookup and is the only
credential `ExactTokenConnectionFactory` can use for a physical miss, including
a disabled-at-admission direct open. A hit acquires nothing beyond that one
resolution, which exact-token keying cannot avoid. Resolution precedes queue
admission, so a slow provider holds no capacity and FIFO order among waiters
for a key starts once each token is resolved. The adapter is dropped right
after resolution, so idle clients and later physical opens hold no provider,
loop or contextvars reference. The driver never closes the provider.
An integer POSIX `expires_on` is known validity checked against the refresh
margin at preparation, checkout and publication; a fresh token inside the margin
fails closed with `TokenExpired`. A missing or `None` `expires_on` is explicit
`UnknownRawToken`, a separate key with no refresh promise; any other type fails
with the driver's controlled `TypeError` cause. Rotation opens a new physical session in
the same family; sessions are never reused across tokens.

Pooled reuse is a caller contract: the provider must cache and return the
identical token string until it rotates, as the Azure Identity SDK cache does.
A provider that mints a fresh token per call, or a wrapper that bypasses the
SDK cache, misses on every connect. Each new token also retires the previous
generation's idle clients, so the pool silently degrades to one physical login
per checkout with no error or warning.

Because the pooled scope is fixed, the provider path fails closed against
national clouds. Before the provider is awaited or any socket opens,
`validate_public_server` derives the SQL resource from the data source host
(`chinacloudapi.cn`, `azure.cn`, `usgovcloudapi.net` and `cloudapi.de` zones
name their own resource) and runs it through `validate_public_scope`, the scope
half of the `validate_public_target` guard the pooled built-in modes apply to
FEDAUTHINFO. The rejection uses their mapping: `OperationalError` with
`pool_reason="PoolError"` and the guard's `ValueError` cause. Other hosts,
including aliases, IP addresses and loopback, are treated as Azure Public.
Sovereign-cloud callers use a direct connection, which keeps the
server-advertised FEDAUTHINFO resource, until a scope override exists.

Provider failures chain the same sanitized `RuntimeError` used for managed
identity, never the provider's message, traceback, nested chain or notes, and
there is no fallback to another identity or an unpooled connect after
admission. Driver-generated token validation causes remain available and
`CancelledError` is preserved. Cancellation or timeout during resolution
cancels the provider task on its loop; a token it returns afterwards is
discarded before keying, so it never reaches the server or the pool. The bridge
holds a separate pool attempt until that task settles, so `aclose()` joins it.

For managed identity, the caller passes the trusted concrete tenant as
`entra_tenant` with `ActiveDirectoryMSI`; `managed_identity_tenant` remains a
managed-identity-only compatibility alias, and supplying both is rejected. An
empty `user_name` selects system-assigned identity, while a client UUID selects
user-assigned identity. System-assigned identity also requires the trusted
current ARM `principalId` as `managed_identity_principal_id`. Preparation
rejects multi-tenant aliases, missing, nil or invalid UUIDs, a system principal
supplied with user-assigned identity, and any password. It binds tenant,
assignment mode, principal or selector, provider, authority and SQL scope before
lookup, including hits. Replacing a system-assigned identity changes its ARM
`principalId`, so the next connect cannot address the previous principal's pool
key. No identity is taken from JWT claims. Tenant comparison is case-insensitive
text: a domain alias is not resolved to a GUID.

For service principal authentication, the caller supplies `entra_tenant`,
`ActiveDirectoryServicePrincipal`, a client UUID in `user_name` and a non-empty
client secret in `password`. The canonical key and authentication binding include
the mode, normalized tenant and client ID, and a process-keyed fingerprint of
the secret. The raw secret is not serialized into either descriptor or exposed
through diagnostics. Rotating it selects a different physical session.

Each pooled connect creates a loop-bound operation adapter. A managed-identity
physical open constructs `ManagedIdentityCredential` through the existing
`azure.identity.aio` bridge; a service-principal physical open constructs
`ClientSecretCredential` through the same bridge. Each call activates a fresh
`OperationAuth` and uses it for the physical open (pooled or
disabled-at-admission). FEDAUTHINFO Azure Public authority and tenant validation
precedes credential construction. The scope ends once login completes; idle
clients keep only the weak callback. Healthy hits acquire no token. Checkout and
final locked publication check the configured margin against the login's UTC and
monotonic validity; an ineligible cached client is destroyed and replaced through
the current call's factory, never refreshed in place. Owned credentials close
after their task settles. Provider failures chain a new sanitized `RuntimeError`,
never the SDK exception's message, traceback, nested chain or notes.
Driver-generated tenant diagnostics remain available and `CancelledError` is
preserved. A fresh token inside the margin fails closed; the pool cannot force
the SDK to refresh its cache. System-assigned construction disables Azure
Identity's workload-identity fallback, so environment `AZURE_CLIENT_ID` cannot
select an unbound principal under the selector-free system-assigned key. Direct
async authentication keeps its existing SDK selection behavior.

The bridge retains a separate pool attempt through Python task completion and
owned-credential cleanup, even after the native acquisition is cancelled or
times out. `aclose()` joins that work within its original shutdown budget;
timeout reports incomplete shutdown and a later `aclose()` can join again.
This tracking also covers disabled-at-admission direct opens.

For managed identity and service principal leases with a nonzero recovery count,
AQE builds a new driver-owned credential bridge on the caller's loop for each
request-sending operation (execute, executemany and
cursor close) and activates the lease's retained callback only for that operation;
see [pooled session recovery](#pooled-session-recovery). The bridge registers a
pool attempt only when recovery actually requests a token, so `aclose()` joins that
credential's cleanup without waiting on idle operations; after shutdown the
registration fails and recovery fails closed. A token is acquired only by a
recovery login, through a credential (`ManagedIdentityCredential` or
`ClientSecretCredential`) created for that token request and closed after it.
With `connect_retry_count=0` no token is acquired after login.

A service principal's secret stays in the one `BuiltInEntraCredential` value the
connect call builds, shared by reference rather than copied. Without recovery it
lives only through the connect call and its token work, as before. With recovery,
the borrowed logical connection also holds it, until close begins, an undelivered
connection is discarded or the last owner drops it; each operation scope and any
recovery token request share it until they settle. Idle pooled clients and their
TDS contexts never hold it, and none of these types implement Debug or Display.
An inactive callback always fails rather than invoking an old loop. No
cross-platform, TLS or live Entra claim follows from loopback tests.

## Pooled session recovery

AQE pooled connections reuse the TDS recovery engine; there is no pool reconnect
loop. Only application requests recover, before they are sent, when recovery was
negotiated and no transaction, unread batch or unrecoverable server state exists.
Checkout initialization/reset, return-time drain and rollback, commit and rollback
never reconnect, and reset acknowledgement stays mandatory. A recovered session
keeps the same lease and capacity slot; TDS aborts the old transport first, and
the server session (and SPID) may change. Recovery clears session-bound prepared
handles, so a later prepared execute prepares again.

| Rule | Implementation |
|---|---|
| One operation deadline | For a pooled lease, execute and each executemany row take one absolute deadline from the query timeout. An implicit BEGIN, recovery and the statement each get the remaining time rounded up to whole seconds. At the deadline the operation's cancel handle stops recovery or sends ATTENTION, and the error is reported as a timeout. When execute or the first executemany row replaces an unread result, that result is drained under the operation's handle, so the deadline settles it rather than its own remaining timeout. If ATTENTION cannot settle a batch the deadline left running, the transport is dropped without a graceful shutdown, so neither a pending nor a failed close holds the timeout or the stream. The clock is checked before every poll, so a worker resuming late cancels before it can let completed recovery send the statement, and TDS never sends a request whose handle was cancelled while it recovered. The absolute deadline also reaches TDS, which refuses to admit a request whose recovery finished past it and checks it again before writing. Without a timeout, TDS bounds recovery by the connection timeout. Direct connections keep their per-step timeouts. |
| No replay | A request that may have reached the server is never resent. Its failure surfaces, and the known-dead client retires the logical connection. |
| Failed, refused or interrupted recovery | `OperationAccess` marks the client dead and the logical connection broken: later operations raise `InterfaceError`, and close discards the lease and releases its slot. Cancellation still surfaces as `CancelledError`. |
| Entra credentials | Execute, executemany and cursor close build the operation's scope only after claiming the operation, so a call refused as busy cannot retire a lease another cursor holds; a scope that then fails to build releases the claim and retires the connection. A missing caller loop is reported before the claim and keeps the connection. `lock_operation_with_auth` activates the lease's retained callback under a scope built for this operation and refuses a changed binding. Releasing the access completes the scope: a recovery login's expiry is recorded, a token inside the refresh margin forbids reuse without failing completed work, and a binding or metadata failure retires the connection. Without an active scope (fetch, transaction completion, finalizers or a disabled-at-admission direct open) recovery fails closed. Managed identity and service principal bindings are immutable configuration, so they are checked at activation and completion rather than on every poll. |
| Exact tokens | A caller-owned `token_provider` is an exact-token source. Its omitted `connect_retry_count` means 0, and preparation rejects a nonzero count before the provider is awaited; the exact-token factory retains no recovery callback, so an exact-token session is never recovered, under its own token or another. A lost exact-token session fails like any unrecoverable one; its lease is discarded, and a later checkout opens only with the token frozen into that checkout's own specification. |

Native Rust and Python mock tests cover these rules; live SQL Server tests use
`KILL` from a second session.

## Internal test and maintenance APIs

The Python `_EntraRecoveryAuth` harness is compiled and registered only in debug
builds, matching the existing fetch-publication test hooks. Build the extension
without `--release` to run its focused bridge tests; those cases skip in release
builds, where the harness is absent. Other credential tests still run.

The public TDS `initialize_session` operation accepts a concrete isolation level
and existing execution options, applies the fixed isolation SET and fully drains
its response without reconnecting. A reset armed before the call must be
acknowledged. No public recovery-suppression helper, policy option or guard is
exposed; ordinary query recovery and execution-option fields are unchanged.
