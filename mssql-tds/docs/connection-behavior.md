# Connection and decoding behavior

Detailed behavior for SDK and driver authors using
[`mssql-tds`](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/README.md).

## Encryption defaults

`ClientContext::default()` selects `EncryptionSetting::Strict` (TDS 8.0).
The server must support that protocol, and its certificate must be trusted and
match the expected hostname. `TrustServerCertificate` does not bypass validation
in Strict mode. For TDS 7.4 with encrypted query traffic, set
`context.encryption_options.mode = EncryptionSetting::On` before connecting.

## JSON capability

LOGIN7 always requests JSON feature version 1. Use
`TdsClient::negotiated_json_version()` to inspect the current physical session:
`Some(1)` means the server enabled JSON; `None` means it omitted the
acknowledgement or returned version 0. Unsupported versions or invalid
acknowledgement lengths fail login. The accessor reflects the latest login
after routing or session recovery; a pool reset preserves it.

## Connection policy and migration

Eligible TCP connections default to MultiSubnetFailover (MSF): attempt all
resolved addresses immediately and use the first successful connection. There
is no Transparent Network IP Resolution (TNIR) first-address phase. One address
is attempted once; zero addresses or more than 64 is an error with MSF on.
MSF off attempts the complete address list sequentially, respecting
`IPAddressPreference`. Parallel mode does not prioritize an address family.
Parallel attempts share the TCP-connect budget, including DNS; sequential
attempts retain their per-address budgets. Both remain inside the existing
login deadline. Cancelling a parallel race synchronously drops its remaining
caller-owned connection attempts before releasing the caller's resources.

Precedence is **explicit connection > application startup default > deployment
environment > built-in true**. Set `MSSQL_RS_MULTISUBNET_FAILOVER_DEFAULT` to
case-insensitive `true` or `false` before starting the application. Other values
are errors unless a higher-priority setting overrides them; the variable is
never reread after the first connection attempt or default lookup. Rust
applications can instead call
`connection::multi_subnet_failover::set_default_multi_subnet_failover(false)`
before first use. Late calls fail. Set this before opening pools; separately
loaded native modules have separate startup state, so use the environment to
configure multiple bindings together. Changing the environment or a default
does not change an established connection, a recovery, or a secondary login.

The Rust `ClientContext::multi_subnet_failover` field changed from `bool` to
`Option<bool>`:

| Value | Meaning |
|---|---|
| `None` | Inherit startup defaults |
| `Some(false)` | Explicit opt-out; sequential TCP |
| `Some(true)` | Explicit MSF; incompatible options are errors |

An inherited on default is suppressed for named pipes, shared memory, LocalDB,
DAC (`admin:`), a nonempty failover partner, or a named instance requiring SQL
Browser (SSRP). Those retain their existing transport/discovery paths.
`tcp:host\instance,port` is eligible because discovery is unnecessary. On Windows,
a local target without a protocol or port (`localhost`, `.`, `(local)`, loopback
IP, or the machine name) also suppresses inherited MSF. Local aliases are
case-insensitive, including `(Local)` and `(LOCAL)`. This retains the
shared-memory-first waterfall, so a local instance with TCP/IP disabled remains
reachable. An explicit per-connection MSF-on value, `tcp:`, or a port still selects
TCP; application and environment defaults do not force local connections onto it.
On other platforms, or for non-local targets, bare names without discovery select
TCP when MSF is on. When TCP is selected, local aliases (`localhost`, `.`, `(local)`)
remain `localhost` for resolution and certificate hostname validation rather than
becoming the machine hostname.
With certificate hostname validation enabled, connecting by IP requires a
matching IP SAN or an explicit expected hostname (`host_name_in_cert` /
ODBC `HostnameInCertificate`). MSF does not relax TLS validation.
This does not implement database-mirroring failover.

`TdsClient::multi_subnet_failover_policy()` reports the captured value, source,
and any applicability suppression; the same fields appear in connection
tracing. Cloned contexts preserve this policy. A caller can deliberately change
the explicit override on a secondary context before opening a new connection;
it cannot bypass the new endpoint's applicability checks.

| Surface | Explicit opt-out | Application startup default |
|---|---|---|
| Rust | `context.multi_subnet_failover = Some(false)` | `set_default_multi_subnet_failover(false)?` |
| ODBC | `MultiSubnetFailover=No` or `SQL_COPT_SS_MULTISUBNET_FAILOVER=OFF` | Set the process environment before driver use |
| Native Python, sync/async | `{"multi_subnet_failover": False}` (also `"No"`) | `mssql_py_core.set_default_multi_subnet_failover(False)` |
| Node.js | `multiSubnetFailover: false` | `setDefaultMultiSubnetFailover(false)` |
| CLI | `--multi-subnet-failover false` | Environment |

Native Python reads `multi_subnet_failover` and
`transparent_network_ip_resolution` from the context dictionary passed to
`PyCoreConnection` or `PyAsyncConnection.connect`. These are dictionary options,
not an ODBC connection-string parser; higher-level clients must forward them.
Check the consuming SDK's mapper before relying on either setting.

ODBC attributes outrank keywords. Omitted native options remain inherited;
native Python also treats `multi_subnet_failover=None` as omission, not false.
Native Python accepts case-insensitive `"Yes"`/`"No"` strings as well as booleans;
other MSF values are errors.
Legacy TNIR off/`Disabled` inputs in ODBC and native Python are accepted no-ops;
on/`Enabled` is unsupported, and invalid values fail validation. **Disabling
TNIR does not disable MSF.** See the
[parity decisions](https://github.com/microsoft/mssql-rs/blob/main/mssql-odbc/docs/parity-deviations.md) for the intentional
differences from msodbcsql and outstanding approval/evidence.

## Request deadlines and interrupted sends

`begin_transaction_with_options`, `commit_transaction_with_options`, and
`rollback_transaction_with_options` accept the same timeout and cancellation
options as `execute`. These options expire when the transaction request returns,
including on error; later savepoint or DTC requests do not inherit them.
Language batches and transaction requests charge serialization and packet-send
time against the remaining response budget. Packet sends reject an expired
deadline before polling the transport; a pending send does not receive a fresh
timeout per packet.

For interrupted-send retirement and transport-failure recovery, see
[Response lifecycle](client-guide.md#response-lifecycle).

## Session recovery cancellation

Cancellation is terminal for the current recovery operation, regardless of the
remaining connection retry count. Recovery returns `Error::OperationCancelledError`
or `Error::TokenAcquisitionCancelled` unchanged rather than retrying or wrapping
it in `Error::SessionRecoveryFailed`. The request waiting for recovery is not
submitted. This also holds when a reconnect completes in the same poll that
observes cancellation: the recovered session is kept and stays usable, and the
request returns `Error::OperationCancelledError` without being sent or counted
by `requests_admitted`.

An `EntraIdTokenFactory` whose provider cancels token acquisition independently of
the request's `CancelHandle` should return `Error::TokenAcquisitionCancelled`.
This distinguishes provider cancellation from command cancellation for language
bindings. Other recovery failures follow the configured retry policy.

## DNS fallback caching

LOGIN7 advertises DNS caching (`0x0B`). Each TCP connection keeps its resolved
addresses until login completes with LOGINACK and a successful DONE. The last
FEATUREEXTACK then decides whether to publish those addresses in the process-wide
fallback cache: DNS bit 0 allows them; a missing or negative DNS acknowledgement
removes the host. A malformed FEATUREEXTACK revokes caching after that accepted
response is drained, then returns its parsing error.

Responses without FEATUREEXTACK leave an earlier allowance unchanged, including
gateway redirects. Rejected, truncated, and authentication-continuation responses
also leave it unchanged, so a failed retry cannot discard its own fallback.
Pending resolutions belong to their connection, not a shared host-limited map.
Concurrent accepted verdicts take effect in completion order and publish each
connection's own addresses. Cached IPv6 addresses retain their scope IDs.

Every connect still attempts DNS first. Fallback is used only if the resolver
returns an error before the connection deadline, including a resolver-reported
timeout. A resolver that remains pending until the caller's deadline expires
does **not** get extra time for a cached TCP attempt. Reserving an earlier DNS
sub-deadline for fallback is not implemented; caching does not guarantee that
every form of DNS outage can be recovered within the login timeout.

The deliberate differences from msodbcsql's eager cache are recorded in the
[ODBC parity registry](https://github.com/microsoft/mssql-rs/blob/main/mssql-odbc/docs/parity-deviations.md).

## TLS read buffering

TLS over TCP, named pipes, or shared memory allocates an 18 KiB read-ahead
buffer per connection, except for macOS Strict TCP using Network.framework.
On the OpenSSL path, one socket read can supply a TLS record's header and
body, at the cost of copying buffered bytes into the TLS engine. Reads of
18 KiB or more bypass an empty buffer; Schannel-direct takes that path
after the handshake once any prefetched bytes are drained.

Login-only encryption keeps the buffer when it removes TLS, so unread
bytes stay with the connection and small plaintext reads still use it.
Connections that never enable TLS do not allocate this buffer. LocalDB
resolves to a named pipe but uses `PreferOff` and typically does not
negotiate TLS.

## TLS on macOS

SQL Server negotiates TLS 1.3 only for TDS 8.0 (`Encrypt=Strict`), where the
handshake runs directly on the connection. Secure Transport, which `native-tls`
uses on macOS, stops at TLS 1.2 and has no post-quantum key exchange. With the
default `tls-network-framework-on-macos` feature, Strict TCP connections are
therefore opened by Apple's Network.framework, which keeps all cryptography in
the operating system. Handshakes tunneled through PreLogin packets (TDS 7.x,
every non-Strict mode) stay on a socket with Secure Transport.

- **Deployment target.** With `tls-network-framework` enabled, artifacts must
  target macOS 10.15 or later. The build rejects a lower
  `MACOSX_DEPLOYMENT_TARGET`, including Rust's default x86_64 target of 10.12.
  Set `MACOSX_DEPLOYMENT_TARGET=10.15` (or later) for the entire build, so the
  final executable or library advertises the correct floor. Apple Silicon's
  default target already meets it. Disabling the feature removes this added
  requirement; it does not lower other dependencies' platform requirements.
- **Protocols and groups.** TLS 1.3 and 1.2 with ALPN `tds/8.0`; TLS 1.0 and 1.1
  are not offered. On macOS 26 and later the ClientHello carries `X25519MLKEM768`
  and X25519 key shares, so a server without post-quantum support, including
  current SQL Server, completes with X25519 and no extra round trip.
  Network.framework offers no way to inspect or force the group; the log records
  the negotiated version, cipher suite, and ALPN protocol. Session resumption is
  off, so every connection presents a certificate to validate or pin.
- **Connection.** Network.framework cannot take over an existing socket, so it
  makes the TCP connection itself. The driver still resolves the name and walks
  or races the addresses as described under
  [Connection policy and migration](#connection-policy-and-migration); each
  attempt is a Network.framework connection to one address with `TCP_NODELAY`,
  the configured keep-alive in whole seconds, and system proxies avoided, as on
  the socket path. On loopback, Strict reads ran within about 10% of the
  tunneled Secure Transport path.
- **Timeouts and failover.** An attempt completes when both TCP and TLS do, so
  the connect timeout covers the handshake: for each address when they are
  tried in turn, and for the whole race under MSF, which goes to the first
  address that finishes both. A server that accepts the connection but stalls
  the handshake is given up at the connect timeout instead of holding the
  attempt until the login deadline. In turn, the next address is tried, and
  the last one fails with `Error::Io` (`TimedOut`); under MSF, the race fails
  with `Error::TimeoutError`. An address that refuses or cannot be reached
  fails with the same `Error::Io` as the socket path, and the next address is
  tried. A server that is reached but fails the handshake or certificate
  checks ends the attempt, as when the handshake follows the TCP connect.
- **Connect stages.** Each attempt's `tcp` stage covers the handshake. An address
  that fails the handshake records a successful `tcp` stage, then a failed
  `tls` stage; after a successful attempt, the `tls` stage records success and
  takes no time. TLS options that contradict each other fail a `tls` stage
  before any address is tried, after the `dns` stage when addresses are tried
  in turn, so a diagnostic connection can still stop after resolution. A
  connection Network.framework cannot set up counts as a socket that cannot be
  created: in turn, it fails that address's `tcp` stage and ends the attempt;
  under MSF, the race moves on. A diagnostic connection's extra connects to the
  remaining addresses are TCP-only, as on the socket path.
  Combined attempts record `includes_tls=true`; a timeout cannot distinguish
  TCP non-acceptance from a stalled TLS handshake. Transport-stop diagnostics
  remain TLS-inclusive, and sqlcmd reports that TCP reachability as unconfirmed.
- **Trust.** Security.framework evaluates the chain under Apple's TLS server
  policy, so keychain roots, administrator-installed CAs, and trust settings
  decide which servers are trusted. The expected name is `host_name_in_cert`,
  else the server name. The policy matches it against the subject alternative
  names, DNS names and IP addresses alike, and ignores the common name. It also
  requires the `serverAuth` extended key usage and rejects overly long validity
  periods; a ten-year certificate fails where an 825-day one passes.
  `TrustServerCertificate` is ignored in Strict mode, as on every platform.
  `server_certificate` pinning skips the chain and name checks, so it also
  accepts X.509 v1 certificates.
- **Shutdown.** Explicitly awaited `close_connection()` sends `close_notify` once
  earlier writes have gone out. If the server stops reading during that close,
  the connection is cancelled after a second, and `close_connection` fails with
  `Error::Io` (`TimedOut`). Dropping the connection instead force-cancels it
  immediately without draining queued writes. Closing also fails if earlier
  writes failed or were still unsent when the connection ended. Closing a
  connection that has already ended with all writes sent succeeds, as on the
  socket path. A peer that
  closes the transport without `close_notify` reads as a clean end of stream,
  as with Secure Transport; TDS framing catches a truncated response. A hard
  abort after an interrupted request write instead force-cancels the connection
  immediately, without draining queued writes or negotiating TLS shutdown.
- **Errors.** All TLS engines report handshake failures as
  `Error::TlsHandshakeError`. The displayed host is the name used for TLS
  server identity validation, which can differ from the network destination.
  A pin mismatch is `Error::CertificateMismatch` on every platform.

`default-features = false` removes the Network.framework path and its `block2`
dependency, which hands Objective-C blocks to Network.framework, so Strict
connections use a socket and Secure Transport (TLS 1.2 maximum).

## Abandoned connection teardown

On macOS Network.framework, dropping a connection force-cancels it before Drop
returns instead of scheduling a graceful drain of queued TLS writes. This applies
to both ordinary and pooled connections, including interrupted handshakes,
redirected login and recovered transports. No disposal option is required.
Other backends' disposal behavior is unchanged.

Explicitly awaited `close_connection()` remains graceful: it drains queued writes
before negotiating the TLS close. Drop abandons the connection instead and does
not guarantee delivery of pending writes.
Local cancellation does not guarantee immediate removal of a server-side session.

## Idle session recovery

`connect_retry_count` is the total number of reconnection attempts: zero disables
recovery and one permits one attempt. `connect_retry_interval` applies between
attempts, not before the first. Recovery is a pre-send check on an eligible idle
session; it never replays an interrupted statement, result fetch or commit.
Recovery and the subsequent request share the command timeout. Without one,
recovery uses the connection timeout. If that budget expires before or during
an attempt, or the next retry interval cannot fit, recovery returns
`Error::TimeoutError` rather than `Error::SessionRecoveryFailed`.

`TdsConnectionProvider::create_client` also retries a transient failure of the
initial connect under the same count and interval.
`create_client_single_attempt` makes one connect attempt, and the returned
client still recovers under those settings; a connection pool uses it.

By default the pre-send check polls the socket before every request. A nonzero
`ClientContext::liveness_check_interval` skips the poll while the last complete
server response (or login, or recovery) is newer than the interval, as SqlClient
does; mssql-odbc sets 1 s. A response's age counts from when the client
finished reading it, not from when its bytes arrived. Back-to-back requests
therefore never poll, and a connection idle for longer than the interval always
does. Inside that window an unobserved
server close is not detected first: the request fails with a connection error
instead of reconnecting, and the connection is marked dead. The next request on
it recovers if the session is still recoverable, so set an interval only when
the caller keeps using a connection after such a failure instead of discarding
it. A session already known to be dead is always recovered or rejected.

Call `TdsClient::probe_connection_dead` to check immediately, even inside the
interval. If the probe finds the connection dead, the next request can recover
before sending if the session is still recoverable.

The dead local transport is synchronously aborted before opening a replacement.
Failed recovery logins also abort their replacement transport without awaiting
graceful shutdown, so cleanup cannot consume the budget and replace a terminal
authentication/configuration error or provider cancellation with a timeout.
Recovery uses the same transient-error classification as initial connection
opening. Cancellation and permanent login, TLS or configuration errors propagate
without further retries or retry-exhaustion wrapping. Successful recovery invalidates
session-bound prepared handles and restores only protocol-supported state.

Exhausting transient retries returns `Error::SessionRecoveryFailed`. A later
command can try again. In contrast, if a replacement login does not acknowledge
recovery or changes the TDS version, server major version, encryption level or
MARS setting, the client rejects it permanently. `is_session_recovery_enabled()`
then returns `false`. Subsequent commands that would attempt recovery return
`Error::SessionRecoveryDisabled` without another login. Open a new connection.

Code matching `Error::ReconnectionValidationFailed(message)` must now match
`Error::ReconnectionValidationFailed { kind, message }` and handle the new
`Error::SessionRecoveryDisabled` variant. Use `mssql_tds::error::ReconnectionValidationKind`
to identify the first failed check without parsing the message.

Pool-owned initialization, reset and return cleanup do not reconnect instead of
validating the existing session. A dead session or missing reset acknowledgement
requires discard. Application recovery retains its original pool slot and
exclusive ownership through completion or discard. Applications do not need a
separate maintenance or recovery API.

Low-level pool implementers use `TdsClient::initialize_session` to apply a
concrete isolation level and fully drain its response without reconnecting.
Arm `prepare_reset_connection(false)` before that call on reuse; reset
acknowledgement is mandatory. The operation does not alter recovery policy for
later application commands. Any initialization error or interruption requires
the pool to discard the client. Return draining and rollback already do not
reconnect. There is no public recovery-suppression switch or guard.

## Execution stack usage

Command execution keeps session-recovery state in a separately boxed future,
allocated only when a dead connection needs recovery. Healthy commands do not
pay for that allocation or carry the login state inline. This reduces caller
stack use for synchronous adapters such as ODBC on musl's small worker stacks,
without moving execution to another thread or changing cancellation and timeout
handling.

Connection establishment boxes the action-chain body once per connection,
inside the cancellation wrapper. This keeps transport attempts, TLS/login, and
client construction out of the caller's future, leaving room for the Driver
Manager and native TLS on small application stacks. Boxing inside the wrapper,
rather than around it, means the wrapper only moves a pointer: when LTO kept the
wrapper's poll out of line, moving the unboxed body cost a ~14 KB stack
temporary. The connection is still polled on the calling thread with the same
cancellation and login deadline; no worker-thread handoff is introduced.

## SQL string decoding

`SqlString::decode` and `to_utf8_string` use the encoding supplied by TDS metadata,
not a byte-order mark (BOM) inferred from the value. Leading BOM-shaped bytes are
data: UTF-16LE `FF FE` remains U+FEFF, `FE FF` remains U+FFFE without switching to
big-endian decoding, and Windows-1252 `EF BB BF` remains U+00EF U+00BB U+00BF.

This behavior also applies to decoded column strings in the `mssql-js` row writer
and the `mssql-py-core` cursor, not just ODBC. Applications using those bindings
can therefore receive leading characters that were previously stripped or decoded
under the wrong encoding. Malformed-sequence handling is unchanged; preserving
raw unpaired UTF-16 units in ODBC `SQL_C_WCHAR` buffers is a separate behavior.
