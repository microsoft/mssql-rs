# Async pool foundation: contributor context

Start here when reading the private Rust/Tokio pool manager and SQL checkout
implementation. The internal Python adapter in
[async_pool.rs](../async_pool.rs) connects them to AQE for opt-in SQL-password,
managed identity, client-secret service principal, caller-owned
`token_provider`, caller-supplied raw access token and driver-owned
`ActiveDirectoryDefault` pooling. It exposes no Deadpool objects or caller-supplied keys.
For a `token_provider` or an `ActiveDirectoryDefault` credential, the same private
boundary resolves one opaque token per logical connect before lookup and freezes
it into a key/open specification; a raw access token
is already resolved and is frozen the same way.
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
| `ConnectSpec` in [connection.rs](connection.rs) | Immutable per-call effective options, authentication mode and expected binding. Native checkout validates SQL password, a trusted system- or user-assigned managed-identity selector, a trusted-tenant client-secret service principal (client UUID and non-empty secret), or a frozen exact token before reservation. It rechecks known exact-token validity immediately before physical open. The admitted exact-token sources are a caller-supplied raw access token, a caller-owned `token_provider` and a driver-owned `DefaultAzureCredential` for `ActiveDirectoryDefault`, all resolved before lookup. |
| `ConnectionFactory` in [connection.rs](connection.rs) | Object-safe physical-open interface receiving the current call's specification and TDS cancellation handle explicitly. |
| `SqlConnectionFactory` in [connection.rs](connection.rs) | Opens a SQL-password connection through `TdsConnectionProvider::create_client` using the current call's specification. After successful login, returns the expected binding and non-token authentication metadata. |
| `ExactTokenConnectionFactory` in [connection.rs](connection.rs) | Opens only from the token already frozen into the current call's specification and reports its known-or-unknown expiry metadata. It has no provider callback or transparent recovery path. |
| `OpenedConnection` in [connection.rs](connection.rs) | Owns one `TdsClient` and its authentication metadata by value. `into_parts()` moves both to the next owner; no shared raw-client owner escapes this handoff. |
| `Isolation` in [session.rs](session.rs) | Selects one concrete transaction isolation SET; rejects `NoChange` before checkout. |
| `AsyncPoolManager::acquire` in [session.rs](session.rs) | Validates pooled options, reserves a Deadpool slot, initializes a fresh connection or resets a cached candidate, and publishes only after authentication checks and fully drained, quiescent initialization. |
| `PoolLease` in [session.rs](session.rs) | Uniquely owns the client and capacity guard. Client access is borrowed from the lease; Drop discards rather than returning a reusable session. |
| `PoolLease::run` in [session.rs](session.rs) | Supplies TDS execution options carrying cancellation and the remaining command budget, rounded up to whole seconds under the original absolute timer. Retains the same slot through recovery and execution. Untimed commands use connection timeout only for recovery. Successful work and TDS-synchronized SQL-server errors may retain a live client; all other execution errors irreversibly mark discard, even without a cached dead flag or open-batch marker. |
| `PoolLease::activate_auth` / `run_authenticated` in [session.rs](session.rs) | Activate the leased physical context's callback with the current-loop adapter and trusted binding reader, then own that scope through tracked work. Reject a scope from another physical context. Check binding before resuming work and before publication, and record successful recovery expiry. A command deadline is optional; cancellation and runtime checks are not. |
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

The private entry point accepts the 21 canonical context fields produced by
Python's connection-string adaptation and login-timeout argument, plus two
optional driver-owned fields from `mssql-python`. These are internal dictionary
entries, not connection-string keywords or public Python options. Deploy native
support before sending them from the consumer.

Sync, async and pooled connections accept `application_id` (unsigned 16-bit)
and `driver_properties` (unsigned 64-bit) as Python integers. Each omitted
field defaults to zero; `None`, booleans and non-integers are invalid.
Neither field is inferred from `application_name`. Both values partition
physical logins through the driver fingerprint, not the authentication binding.

Pooled preparation rejects unknown fields, token factory/attribute hooks,
trusted authentication, invalid types and unsigned/range violations. The
`token_provider` is a separate connect argument, not an option field. Pooled
preparation removes a plain-string `access_token` from the options and uses
only its fingerprint in the key. It reuses native authentication, enum and
context validation rather than adding a connection-string parser.

| Classification | Effective settings |
|---|---|
| Partition | Endpoint/instance, database, exact SQL principal/password, application name/intent, application ID, driver properties, TLS/trust/certificate/SPN, packet size, IP preference, keep-alive, login timeout and recovery count/interval |
| Equivalent | Canonical adapted inputs independent of dictionary order, accepted enum casing/defaults, implicit/explicit SQL password and Trusted_Connection=No, inherited MSF matching an explicit effective value |
| Rust ODBC behavior | PacketSize=0/omission uses TDS default 8000; nonzero sizes clamp to 512-32768. Unknown IP preference resolves to IPv4First. Keep-alive inputs have already been converted to milliseconds by the existing Python adapter |
| Fixed native defaults | Workstation, language, library/version and remaining User-Agent fields are taken from the prepared native context, not guessed by Python |
| Rejected | Unsupported fields and authentication modes; no arbitrary key or attrs_before seam (mssql-python decodes `attrs_before[1256]` to the plain `access_token` string before py-core) |

Structured serialization is versioned and preserves empty strings, Unicode and
field boundaries. The whole descriptor and the separate principal/credential
binding are HMAC-SHA256 fingerprints with domain separation and one private
random process key. Cryptography reuses TDS's approved native providers
(Windows CNG, Apple native crypto and OpenSSL), not a new crypto implementation.
Routine diagnostics redact both prepared objects and opaque fingerprints.

No lease settings are accepted by this physical-spec seam. Native checkout
applies requested isolation and creates fresh logical settings. Recovery values
remain in the fingerprint, so pooled sessions are reused only with the same
effective count and interval. The native AQE adapter validates them (count
0-255, interval 1-60 seconds). SQL password keeps the connection-string defaults
(count 1, interval 10) when they are omitted, and zero disables recovery. Entra
(including `ActiveDirectoryDefault`), `token_provider` and raw `access_token` connections require a
count of zero, which is also their default. See [pooled session recovery](#pooled-session-recovery).
Managed identity uses the same physical-option classification with the identity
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
raw token, token factory or Entra binding arguments), recovery count
must be zero, and the context must already pass native preparation. Only after
that does the adapter resolve the token and call
`prepare_exact_token_connection`, which repeats the same checks.

A raw `access_token` follows the same rules through
`validate_access_token_context`: it must be a non-empty string and the only
authentication source (no Authentication, UID, PWD, trusted connection,
`token_provider`, token factory or managed identity binding arguments), and
every error omits the token. It is then prepared synchronously, before
admission, as `ResolvedAccessToken::new(token, None)` with no provider call.

Pooled `ActiveDirectoryDefault` uses the same exact-token preparation through
`prepare_default_credential_context`. It requires the trusted concrete tenant in
`entra_tenant` and rejects multi-tenant aliases, UID, PWD, raw tokens, a
`token_provider` and managed identity binding arguments before any credential is
constructed. `DefaultAzureCredential` can resolve to a different identity over
time and no verified stable binding contract exists, so the key is the exact
token fingerprint, never a principal. The source and normalized tenant are added
to the descriptor and the rotation family only to separate Default sessions from
caller-provider sessions; they never merge two tokens. Pooled Default is never
recovered: the adapter turns an omitted `connect_retry_count` into 0 and
rejects a nonzero count with `InterfaceError` before any credential exists, and
preparation rejects a nonzero count again.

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
  recovery settings and requires zero for Entra and exact-token modes. Checkout checks returned metadata for binding equality and
  non-token authentication before using a client.
- Pool initialization/reset uses TDS `initialize_session`, whose private
  per-operation path never reconnects or changes application recovery policy.
  Return drains and rolls back through operations that already never reconnect.
  Recovery is application pre-send work, never a substitute for reset acknowledgement
  or a reason to reconnect during return. AQE borrows the client through
  `OperationAccess`, which retires a lease whose client it leaves known dead.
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
plus three exact-token sources: a caller-owned async `token_provider`, a caller-supplied raw access token and
a driver-owned `DefaultAzureCredential` for `ActiveDirectoryDefault` with a
trusted `entra_tenant`, all keyed by the exact token. Certificate credentials,
other Entra and trusted modes stay gated.

A raw access token arrives as the plain `access_token` context string; the
ODBC `SQL_COPT_SS_ACCESS_TOKEN` structure is decoded once by mssql-python and
never reaches py-core. The token is an already-resolved exact token with
explicit `UnknownRawToken` expiry: it is keyed apart from a known-expiry token,
reused under the same key without any refresh promise and opened on a miss only
through `ExactTokenConnectionFactory`, including a disabled-at-admission direct
open. A different token never reuses another token's session. Raw and provider
tokens with the same physical options share one exact-token family, so the
rotation rule above applies: admitting a different token retires the settled
idle generation of the earlier token. Same-token reuse therefore holds only
until another token of that family is admitted, and callers alternating several
principals' tokens on identical options open a new login at each switch; busy
sessions are never interrupted. The same rules
reject other authentication sources on the direct path, which reports
`InterfaceError` before any socket opens. The driver requests no scope for a
raw token and sends it as supplied, so the national cloud guard below does not
apply: a caller holding a sovereign-audience token can pool it.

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

Because the pooled scope is fixed, the provider path (and pooled
`ActiveDirectoryDefault`, below) fails closed against national clouds. Before
the provider is awaited, a credential is constructed or any socket opens,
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

For pooled `ActiveDirectoryDefault`, the same resolver runs exactly once per
logical connect, before lookup and including on hits, under the original
deadline. Lookup precedes login, so the server's FEDAUTHINFO cannot choose the
tenant: the adapter passes `https://login.microsoftonline.com/<entra_tenant>/`
as the STS URL, the built-in bridge validates it as an Azure Public authority and
requests that tenant (`get_token(scope, tenant_id=...)`) from a
`DefaultAzureCredential(authority="login.microsoftonline.com")`. The credential
is driver-owned and scoped to one token attempt on the caller's loop: it is
constructed when the attempt starts and closed exactly once after the token
task settles, including after failure, cancellation and timeout, and the token
is published only after that close completes. A separate pool attempt is held
until close settles, so `aclose()` waits for it within its shutdown budget and a
later `aclose()` can rejoin it. The adapter is dropped after resolution, so idle
clients keep no credential, loop or contextvars reference. Unlike a custom
provider, a driver-owned credential must report an integer `expires_on`; a
missing or invalid value fails with the driver's controlled cause, and a token
inside the refresh margin fails closed with `TokenExpired`. Default can switch
identities, so the key is the exact token: an equal token reuses its session,
another token opens a new one and never reuses another token's session. Failure
semantics match the custom provider: sanitized `OperationalError` causes,
preserved `CancelledError`, `AcquireTimeout` at `ResolveToken`, late tokens
discarded, capacity restored, and no fallback to another identity or an unpooled
connect after admission. It requests the same fixed Azure Public scope, so a
national cloud server fails `validate_public_server` before any credential is
constructed. Without `pool`, direct Default keeps requesting the server's
validated FEDAUTHINFO tenant and resource.

Pooled Default reuses a session only when `DefaultAzureCredential` returns the
identical token. The credential is created per logical connect and closed after
it, so idle clients hold no credential, and any token cache that lives only in
that instance is discarded with it. A source with such a cache is expected to
return a new token on every connect; each new token logs in again and retires
the previous token's idle clients, with no error or warning. The driver passes
only `authority`, so no persistent cache is configured. Checked against
azure-identity 1.27.1, the chain members are expected to behave as follows:

- `EnvironmentCredential` (client secret or certificate) and
  `WorkloadIdentityCredential` cache in an in-memory MSAL cache owned by the
  instance: a new token per connect, so no reuse.
- `ManagedIdentityCredential` also caches per instance, so every connect calls
  the managed identity endpoint. Reuse holds only while that endpoint returns
  its own cached token, which azure-identity does not control.
- `AzureCliCredential`, `AzureDeveloperCliCredential` and
  `AzurePowerShellCredential` do not cache and run the tool on every call.
  Reuse holds only while the tool returns its own cached token.
- `SharedTokenCacheCredential` reads the persistent cache shared by Microsoft
  developer tools, so reuse holds while that cached access token is valid.
- `VisualStudioCodeCredential` is not characterized here.

When reuse matters, omit `Authentication` and pass one long-lived, caller-owned
credential with its own cache (for example a `ClientSecretCredential` or
`ManagedIdentityCredential` kept for the application's lifetime) as
`token_provider`, so that cache survives across connects. The CLI credentials
do not cache, so they keep the tool-dependent behavior above either way.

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

Pooled AQE Entra connections require `connect_retry_count=0`, so no token is
acquired after login. `run_authenticated` keeps the binding and expiry checks for tracked
recovery work; an inactive callback always fails rather than invoking an old
loop. No cross-platform, TLS or live Entra claim follows from loopback tests.

## Pooled session recovery

Only pooled SQL password connections recover, through the TDS recovery engine;
the pool has no reconnect loop of its own. Pooled Entra connections, including
`ActiveDirectoryDefault`, and `token_provider` connections never recover. Physical opens use
`TdsConnectionProvider::create_client`, so they retry with the same settings as
a direct connect. Checkout discards a session whose
socket is closed and opens or reuses another. On a borrowed connection, only an application request recovers,
before it is sent, when recovery was negotiated and no transaction, unread batch
or unrecoverable server state exists. A request that may have reached the server
is never resent. The recovered session keeps the same lease and capacity slot;
its server session (and SPID) may change, and session-bound prepared handles are
prepared again. Statement timeouts are the same as on direct connections.

`OperationAccess` in [async_handle.rs](../async_handle.rs) is AQE's exclusive
client access for one claimed operation. When it ends with a pooled client known
dead, including after failed, refused or interrupted recovery, the logical
connection is broken: later operations raise `InterfaceError`, and close discards
the lease and releases its slot instead of returning it to idle.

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
