# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/), and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- Multiple Active Result Sets (MARS) over `[MC-SMP]`, opt-in and off by
  default in every crate. `mssql-tds`: `ClientContext::mars_enabled` and
  `TdsClient::create_request()`, an owned `Send` `TdsRequest` that lets one
  client run concurrent requests, bulk copies, data-at-execution streams and
  shared transactions; a request dropped while it may still run is cancelled
  and settled, or the connection is retired. `mssql-odbc`: `MARS_Connection`
  and `SQL_COPT_SS_MARS_ENABLED`, one session per statement handle. `mssql-rs`:
  `Config::mars(bool)` and request streams that borrow `&Client`.
  `mssql-js`: `marsEnabled` and `SqlJsConnection.createRequest()`.
  `mssql-py-core`: `mars_enabled` in the pool key, multi-cursor use, and pooled
  async MARS connections. `mssql-mock-tds` gains an SMP engine
  with MARS fault injection. Transaction requests wait for finished requests
  whose response's last packet is still owed (SQL Server error 3981
  otherwise), and implicit begins use `begin_transaction_if_none`, checked
  under the transaction lock, so concurrent sessions begin one transaction;
  `last_transaction_request_began` tells a caller undoing a failed BEGIN
  whether it began one. See `docs/mars-design.md`.

- `mssql-sqlcmd`: sqlcmd diagnose recognizes the certificate failures macOS's
  TLS stack reports (Security.framework's messages for an invalid or untrusted
  certificate chain, an expired or not yet valid certificate, and a host name
  mismatch, or their `error code <N>` form), so the Connection attempt row,
  the finding and the JSON `tlsFailure` name the reason on macOS as on other
  platforms. A certificate valid for longer than macOS's trust policy allows
  (more than 825 days, or 398 for a certificate from a root that ships with
  macOS) reads "the server's certificate is
  valid for longer than this computer accepts" and "TLS failure: certificate
  valid for longer than allowed", with the JSON `tlsFailure` `trustChain`.
  The status's symbolic name (for example `errSSLXCertChainInvalid`)
  is shown like `SEC_E_UNTRUSTED_ROOT`, never the number.

- `mssql-sqlcmd`: the JSON `tlsFailure` of sqlcmd diagnose follows the TLS
  failure's reason, never the user's input: a certificate file that is missing
  or unreadable has no `tlsFailure` and no status `code` whatever its path says (a path with
  "self-signed certificate" no longer reads `trustChain`), and a host name
  that holds a status or phrase no longer changes the reason, the `code` or
  the wording.

- `mssql-sqlcmd`: sqlcmd diagnose words the client library's own I/O errors in
  plain words, in the text and the JSON `errors[].message`: a LocalDB instance
  that could not be started or queried, or LocalDB that could not be loaded
  (for example `sqlcmd diagnose -S "(localdb)\typo"`), no longer show the
  library function names or the hex error code ("the LocalDB instance could
  not be started"), and any other I/O text naming a library function or a hex
  code reads "an input or output operation failed". The LocalDB statuses a
  user can act on (nine, documented for the start and query calls) say why
  (for example "the LocalDB instance does not exist; check the instance
  name", "LocalDB is not installed on this
  computer"), and the JSON `os` record's `code` is the status's name (such as
  `LOCALDB_ERROR_UNKNOWN_INSTANCE`), never the hex value; other statuses keep
  the generic sentence and the `code` `failed`. The operating system's own
  words are unchanged. New message ids are appended to the catalog.

- `mssql-sqlcmd`: sqlcmd diagnose's Connection attempt row no longer calls a
  pinned certificate that differs from the server's, or a server that
  presented none, an "untrusted certificate chain": it says "TLS failure:
  certificate differs from the certificate file" or "TLS failure: no server
  certificate presented" (the JSON `tlsFailure` stays `trustChain`, unchanged).
  A server certificate file that could not be read now reads "the server
  certificate file that was given could not be read: <the operating system's
  reason>" instead of "the check could not be completed", in the text and JSON
  reports. New message ids are appended to the catalog.

- `mssql-sqlcmd`: sqlcmd diagnose no longer records the errors of its own
  evidence attempts after sqlcmd's own connection failed. The evidence login
  and the TLS-only handshake still add their findings (for example "The TLS
  handshake failed: ... (SEC_E_UNTRUSTED_ROOT)."), the connection attempt's
  `tlsFailure`, `failedPhase`, `diagnosticClient` and phases, the
  classification and the limitations, but their errors no longer appear in
  the JSON `errors` as `superseded` records: it lists the errors the text
  report prints (the driver's records and the preliminary checks' own). Keys,
  values and `contractVersion` (`1.0`) are unchanged; other `superseded`
  records (a transport sqlcmd moved past) are kept as before.

- `mssql-sqlcmd`: sqlcmd diagnose shows TLS and client failures in plain
  words. A TLS failure reads "The TLS handshake failed: the server's
  certificate chain was issued by an authority that is not trusted
  (SEC_E_UNTRUSTED_ROOT)." instead of echoing the client library's text (a
  Windows function name, the hex status and `for 'host'`), with one sentence
  per kind of failure; the Connection attempt row says "TLS failure: untrusted
  certificate chain" instead of the `trustChain` token; the finding that a TLS
  handshake of diagnose's own did not complete, and every other failure of
  diagnose's own checks, is worded from its type (the operating system's own
  message without Rust's `IO error:` and `(os error N)`, no platform function
  names). The Client line no longer names the driver, and neither does any
  JSON key (the `driver` field of the connection attempt is removed). No
  period is added after a URL a message ends with. The JSON keeps
  `tlsFailure` and the phases; `errors[].message` of an operating system
  error no longer carries Rust's wrappers or its closing period.

- `mssql-sqlcmd`: sqlcmd diagnose's JSON report no longer carries the client
  library's text. The `errors[].message` of a record of diagnose's own checks
  (`tls`, `client`, `sspi` and `gssapi`, including the ones kept `superseded`)
  is the plain wording the text report uses, for example "the server's
  certificate chain was issued by an authority that is not trusted
  (SEC_E_UNTRUSTED_ROOT)" instead of "TLS handshake failed for '127.0.0.1':
  InitializeSecurityContextW failed: SEC_E_UNTRUSTED_ROOT
  (status=0x80090325)", and a `tls` record's `code` is now the platform's
  symbolic status (`SEC_E_UNTRUSTED_ROOT`) when the client gives one. A phase
  of a transport sqlcmd moved past is worded the same way. Keys, values,
  `superseded`, `fromMessageText` and `contractVersion` (`1.0`) are unchanged;
  the driver's, SQL Server's and the operating system's own messages stay as
  they are, and the text report is unchanged.

- `mssql-sqlcmd`: in sqlcmd diagnose's text report, the Connection attempt row
  shows the phases of diagnose's own evidence login as an ordinary row does,
  whatever its outcome, without the "diagnose's own check: ..." wrapper (and,
  when it connected, without the login time; with no phases, nothing): for
  example "pre-login 1 ms, TLS 5 ms FAILED; TLS failure: untrusted certificate
  chain". The Limitations say once that this evidence comes from diagnose's own
  connection whenever the row shows such details. The JSON keeps every phase.
  The finding "A separate connection made by diagnose reached the same
  server with the same settings while sqlcmd's own connection failed..." is
  removed from the text and JSON reports; the classification, errors and exit
  code are unchanged. The catalog entries stay, unused.

- `mssql-sqlcmd`: sqlcmd diagnose's connection attempt now also shows the
  server certificate and the pre-login and TLS times after a driver failure
  that diagnose does not repeat with a login of its own: SQL Server refusing
  the login (18456) or the database (4060), or a login method diagnose does
  not model, whenever the TCP connection was reached. diagnose makes one more
  connection that stops after the TLS handshake, as it does after a successful
  connection, and sends no login or password. The classification, findings,
  errors and exit code are unchanged; the limitation that this evidence is of
  diagnose's own connection is now given for these runs too. When that
  handshake fails or runs out of time, after a driver failure or a success,
  the connection attempt gets one informational finding ("A TLS handshake made
  by diagnose itself did not complete: <reason>." or "... within the time
  limit."), which claims no cause and does not change the driver's result.

- `mssql-sqlcmd`: sqlcmd diagnose's report messages that named internals
  (`mssql-tds`, "the diagnostic client", "the ODBC driver") now speak of
  "sqlcmd's own connection" and "diagnose's own check" or "a separate
  connection made by diagnose", with the same meaning and attribution; ids,
  placeholders and JSON keys are unchanged, and no translation of them
  existed yet.

- `mssql-sqlcmd`: sqlcmd diagnose's JSON `reviewBeforeSharing` has one note,
  never both: the errors note whenever the JSON holds any error (it keeps and
  shows superseded errors and driver records the text report does not print),
  otherwise the findings note when a finding quotes a message. The text
  report prints its notes by what it prints, as before.

- `mssql-sqlcmd`: sqlcmd diagnose's text report is in plain words: the
  outcome ("issue detected"), execution status, login result ("Integrated:
  succeeded") and specialist area ("not determined (could be: driver,
  network, SQL Server)") instead of the JSON document's tokens, which stay
  unchanged in JSON; an error of diagnose's own checks is named
  "sqlcmd diagnose" instead of `mssql-tds`; an error line ends in one period
  without stray whitespace; the review note stands on its own line after the
  list; and the line about how database and user names are shown is printed
  only when the run has one. New message ids are appended to the catalog; the
  ActiveDirectoryIntegrated limitation uses a new id and wording ("sqlcmd does
  not say whether this -G login used Microsoft Entra or Windows authentication
  (Kerberos on Linux and macOS)").

- `mssql-sqlcmd`: sqlcmd diagnose no longer reports an SPN, a Kerberos ticket
  cache or the Kerberos limitations (SPN, encryption types, KDC time) for an
  integrated login whose endpoint is this computer over shared memory, or, on
  Windows only, the loopback over TCP (the final host after a routing
  redirect), where the login ends on NTLM, unless diagnose's own login to it
  negotiated Kerberos with the SPN. Off Windows a loopback login
  still uses Kerberos and keeps them. No limitation about the clock is
  shown for such an endpoint, as a clock difference matters only to Kerberos.
  Remote endpoints, and this computer's own
  name over TCP, are unchanged.

- `mssql-sqlcmd`: a data source that sets `Authentication` (a login method
  outside the modeled ones, e.g. `ActiveDirectoryMsi`) or `ClientCertificate`
  can be reported by the library, which states a limitation; the library does
  not evaluate either. Native sqlcmd still refuses these data sources until
  its own change passes the new fields (pending). The
  C request struct gains the appended `authentication_name` and
  `client_certificate_set` and `MSSQL_SQLCMD_AUTH_OTHER` (5); the name of a
  method the library evaluates (`SqlPassword`, `ActiveDirectoryPassword`,
  `ActiveDirectoryIntegrated`, in any case) is rejected with
  `MSSQL_SQLCMD_INVALID_ARGUMENT` as an `AUTH_OTHER` name. The library
  makes no login of its own with such a method and no TLS handshake of its own
  with a client certificate (only whether it is set is given, never its
  value); sqlcmd's own connection attempt shows whether it works (AB#50978).

- `mssql-sqlcmd`: a `serverList` output entry and the C function
  `mssql_sqlcmd_json_add_server_list` for `sqlcmd -L`/`-Lc` with `--format
  json`: the discovered server names in order, an empty list for none found,
  and no entry (only `error` entries) for a failed discovery. A proposal under
  contract version 1.0; native sqlcmd does not call it yet (AB#49012).

- `mssql-sqlcmd`/`mssql-tds`: sqlcmd diagnose reports the endpoint a routing
  redirect sent the client to and the TCP connect there; the server
  certificate's validity (by the client's clock), name match, validation
  status and, with local detail, subject and alternative names; and the data
  source settings `ServerSPN`, `AttachDBFileName`, `ServerCertificate`,
  `Failover_Partner`, `IpAddressPreference` and `TransparentNetworkIPResolution`
  with their sources. `mssql-tds` adds a `certificate` connect stage, the
  redirect's `host` and `port` on the `login` stage, and a
  `DiagnosticStop::Tls` diagnostic stop (after the TLS handshake, before
  login), as trace fields and a diagnostic option only; no connection
  behavior changes. sqlcmd uses that stop for one extra handshake after its
  own driver connected, to report the certificate and the pre-login and TLS
  times. The C request struct gains appended fields (AB#49439, AB#49441,
  AB#50978).

- `mssql-tds`: `SecurityContextProvider` trait and
  `ClientContext::security_context_provider` to replace the built-in
  SSPI/GSSAPI context for integrated auth, e.g. NTLM on Linux/macOS (#707).

- `mssql-tds`: `ClientContext::entra_integrated_sspi_fallback`, off by
  default: an `ActiveDirectoryIntegrated` login then uses SSPI (Kerberos off
  Windows) unless the server's pre-login answer requires Microsoft Entra on an
  encrypted connection, as the ODBC driver decides. The connect stages record
  the server's answer (`fed_auth_required`) and the choice (`authentication`)
  (AB#49431).

- Shared MultiSubnetFailover (MSF) startup configuration: explicit connection
  setting > application default > `MSSQL_RS_MULTISUBNET_FAILOVER_DEFAULT`
  (`true`/`false`) > built-in on. Rust, native Python, and Node.js expose
  startup setters; the CLI accepts `--multi-subnet-failover true|false`.
  Defaults freeze on first use; late setters fail. Connection policy and its
  source are traced and retained for recovery and secondary connections
  (AB#49293).

- `mssql-odbc`: `SQL_COPT_SS_MULTISUBNET_FAILOVER` accepts off/on before
  connecting, overrides the matching keyword, and reports the connection's
  effective policy. Out-of-range values are `HY024`; changes while connected
  are `HY011` (AB#49293).

- `mssql-odbc`: `SQLGetData` conversions from `varchar(max)` and `nvarchar(max)`
  into supported numeric and date/time C targets, with the existing
  bound-fetch 1 MiB source-data cap (AB#47238).

- `mssql-odbc`: input parameter binding (`SQLBindParameter` with
  `SQL_PARAM_INPUT`) for the character and integer type families. Any other
  `ValueType` → `ParameterType` pairing is rejected at bind time with `HYC00`,
  including when the bound value is `SQL_NULL_DATA`: a SQL type that cannot
  carry a value cannot carry a typed NULL either, so an application never gets a
  binding that works for `NULL` and fails on its first real value. `ColumnSize`
  is validated against the `ParameterType` at bind time (`HY104`), matching
  msodbcsql's `CheckSqlPrecScale`.

- `mssql-tds`: `SqlType::Variant` for passing `sql_variant` values as RPC / `sp_executesql`
  parameters.

- `mssql-tds`: server INFO/warning messages are now captured and retrievable.
  New public `SqlInfoMessage` and `SqlServerDiagnostics` types in
  `mssql_tds::error`, a new `Error::from_sql_diagnostics` constructor, and
  `TdsClient::info_messages()` / `TdsClient::take_info_messages()`. INFO tokens
  from batch, RPC, result-set draining, login, and bulk copy are accumulated
  instead of discarded.

- `mssql-odbc`: server informational/warning messages are surfaced as
  diagnostic records (`SQLGetDiagRec` / `SQLGetDiagField`), and successful calls
  that observed them return `SQL_SUCCESS_WITH_INFO`
  (`SQLDriverConnect`, `SQLExecDirect`, `SQLExecute`,
  `SQLFetch` / `SQLFetchScroll`, `SQLGetData`, `SQLMoreResults`,
  `SQLCloseCursor` / `SQLFreeStmt(SQL_CLOSE)`, `SQLDescribeParam`,
  `SQLSetConnectAttr(SQL_ATTR_CURRENT_CATALOG)`). A message consumed by a fetch's
  terminal read-ahead is posted by the call that read it: a fetch or
  terminal-column `SQLGetData` that delivered data returns
  `SQL_SUCCESS_WITH_INFO`, and a zero-row fetch keeps `SQL_NO_DATA` while
  leaving the record retrievable (AB#48821).

- `mssql-odbc`: catalog functions — `SQLTables`, `SQLColumns`, `SQLPrimaryKeys`,
  `SQLForeignKeys`, `SQLSpecialColumns`, `SQLStatistics`, `SQLProcedures`
  (W variants). Each dispatches to the matching SQL Server system stored
  procedure (`sp_tables`, `sp_columns_100`, `sp_pkeys`, `sp_fkeys`,
  `sp_special_columns_100`, `sp_statistics_100`, `sp_stored_procedures`) via RPC,
  renames the ODBC 2.x column names those procedures emit to their ODBC 3.x
  equivalents, and clears the NOT NULL flags the specification mandates —
  matching msodbcsql. A supplied catalog scopes the call to that database via a
  three-part qualified procedure name; a nonexistent catalog yields an empty
  result set instead of an error, also matching msodbcsql.

- `mssql-py-core`: Arrow bulk copy now accepts `Utf8View` and `BinaryView`
  columns, allowing Polars DataFrames to load without first converting the
  DataFrame to a PyArrow table.

- `mssql-tds`: DNS caching. LOGIN7 always advertises feature extension `0x0B`,
  as msodbcsql does. When a server acknowledges it, the addresses that
  connection resolved are kept in a process-wide cache and used only if a
  later resolution of that host fails, so connections survive a DNS outage.
  Verdicts take effect only after LOGINACK and a successful terminal DONE.
  A FEATUREEXTACK without a positive DNS acknowledgement removes the host;
  a rejected or incomplete response, or one with no FEATUREEXTACK at all,
  leaves the cache unchanged (AB#49294).

- `mssql-tds`: Enhanced Routing. LOGIN7 always advertises feature extension
  `0x0F`, as msodbcsql does, and the client follows ENVCHANGE type 21 to the
  routed server and logs in to the routed database. A type 21 route without
  an Enhanced Routing acknowledgement of 1 fails the login, matching msodbcsql
  (AB#49295).

- `mssql-tds`: TLS 1.3 and the post-quantum `X25519MLKEM768` key exchange on
  macOS for TDS 8.0 (Strict) connections. The default-enabled Network.framework
  feature requires a macOS deployment target of 10.15 or later; lower targets
  fail at build time. Strict TCP connections are opened
  through Apple's Network.framework, with certificates still evaluated by
  Security.framework, so keychain roots and trust settings apply. The connect
  timeout covers the TLS handshake on this path. The post-quantum group needs
  macOS 26 and a server that offers it; current SQL Server negotiates X25519.
  TDS 7.x handshakes remain on Secure Transport (TLS 1.2 maximum). The
  default-on `tls-network-framework-on-macos` feature controls this;
  `default-features = false` restores native-tls throughout. Handshake failures
  surface as `Error::TlsHandshakeError` on every engine.

- `mssql-tds`: `TdsClient::try_read_row_column_into` and
  `TdsClient::read_row_column_into` read a pull-cursor column into the
  caller's `RowWriter` and report a `ColumnRead`, so a caller that keeps its
  own storage does not materialize each value.

- `mssql-tds`: `ResolvedDecoder::restart_without_bom_handling` starts a new
  stream in an existing decoder, keeping its `encoding_rs` allocation.

- Initial public release of the mssql-rs workspace.

### Changed

- `mssql-sqlcmd`: sqlcmd diagnose tries a server's IPv4 addresses first when
  no `IpAddressPreference` is given, as the ODBC driver does, so the address
  order `tcpConnect` reports changes for every run; the text `Client:` line
  names sqlcmd's version and the ODBC driver and no longer shows the per-step
  time limit; a pinned certificate (`ServerCertificate`) that does not match is
  classified `trustChain` instead of `hostnameMismatch`; and the JSON report
  follows the text report: `login` holds the authentication method and
  outcome, unset fields are left out, and `coverageMatrixVersion`,
  `sqlcmd.platform`, `client.connectionClient` and `target.authentication` are
  removed.

- `mssql-tds`: `Error::TlsHandshakeError` now covers failures from all TLS
  engines. Its `source` is now boxed and the placeholder `cert_sans` field was
  removed; this is a breaking public API change.

- Eligible TCP connections now default to immediate parallel MSF attempts,
  without TNIR's first-address phase. Explicit non-TCP transports, failover
  partners, and named instances requiring SSRP suppress an inherited on
  default; Windows local targets without a protocol or port retain their
  shared-memory-first path unless MSF is explicitly enabled for the connection.
  Explicitly enabling incompatible MSF is an error. More than 64
  resolved addresses is an error with MSF on, not a truncated race; MSF off
  walks the full list sequentially. See parity decisions 34 and 35 (AB#49293).

- Rust API migration: `ClientContext::multi_subnet_failover` is now
  `Option<bool>`: use `None` to inherit, or `Some(false)` to opt out.
  Python dictionary and JS object options preserve omission and explicit false.
  Native Python `multi_subnet_failover=None` also inherits the default.

- TNIR is deliberately unsupported. ODBC
  `TransparentNetworkIPResolution=Disabled` / `SQL_COPT_SS_TNIR=OFF` and native
  Python `False` / `"Disabled"` are compatibility no-ops, **not MSF opt-outs**.
  Enabling TNIR returns `HYC00` in ODBC or an exception in native Python;
  malformed values are rejected. Use `MultiSubnetFailover=No` or the equivalent
  native option to select sequential connections (AB#49293).

- `mssql-tds`: `Error::Redirection` has a new `database` field, set when the
  server routes the connection with Enhanced Routing. Routing ENVCHANGEs are
  now acted on after the whole login response is read rather than mid-stream.
  A routing ENVCHANGE (type 20 or 21) must follow LOGINACK and be the only one
  in the login response ([MS-TDS] 2.2.7.9); otherwise the login fails with a
  protocol error instead of following a route, matching msodbcsql.
  Both routing types now validate the token and routing-data lengths, empty
  old value, TCP protocol, non-zero port, and bounded server name before
  continuing to the next token. A malformed or truncated response after the
  routing token fails the login instead of being skipped (AB#49294).

- `mssql-odbc`: empty character values retrieved as numeric or GUID C targets
  now return success with indicator 0 and leave the value buffer unchanged,
  matching msodbcsql18 for bound and unbound retrieval. Empty date/time
  literals still return `22018`.

- `mssql-odbc`: `SQLBindCol` now accepts `SQL_C_DEFAULT` and resolves it at
  fetch time from the current result column's SQL type, using the same mapping
  as `SQLBindParameter`. Wide character columns resolve to `SQL_C_WCHAR` and
  `uniqueidentifier` to `SQL_C_GUID`, where msodbcsql resolves both to its ANSI
  `SQL_C_CHAR`.

- `mssql-tds`: LOGIN7 now encodes Unicode field lengths as UTF-16 code units
  and rejects oversized records instead of producing malformed packets. This
  fixes login failures with non-ASCII usernames, passwords, database names,
  hostnames, and application names across all bindings.

- `mssql-tds`: `TdsClient::language()` now returns the language negotiated at
  login (from the server's `ENVCHANGE`) instead of always returning an empty
  string, matching its documentation.

- `mssql-tds`: `TdsClient::read_row_column` now returns `CursorColumn::Value` as a
  struct variant, `CursorColumn::Value { value, variant_base }`, where
  `variant_base` is the underlying `TdsDataType` a `sql_variant` value carried
  (`None` for non-variant columns and for NULL variants). The value cannot always
  recover the declared base type — `varchar` and `nvarchar` both decode to a
  string — so it has to come from the wire header. This replaces the
  `CursorColumn::Value(ColumnValues)` tuple variant; pattern matches need
  `CursorColumn::Value { value, .. }` and constructors need the field form.

- `mssql-tds`: `Error::SqlServerError` now carries a `SqlServerDiagnostics`
  (`{ diagnostics }`) grouping server errors *and* informational messages,
  replacing the previous `{ errors: Vec<SqlErrorInfo> }` shape. The
  `Error::from_sql_error` / `Error::from_sql_errors` constructors are unchanged.
- `mssql-tds`: a failed login now surfaces **all** server ERROR tokens (not just
  the last) plus any INFO messages via `Error::SqlServerError { diagnostics }`.
- `mssql-tds`: `TdsClient::info_messages()` reflects only the current command;
  each `execute*` call resets the informational-message buffer at entry.
- `mssql-tds`: bulk copy (`BulkCopy::write_to_server_zerocopy`) resets the
  informational-message buffer at entry and accumulates INFO across all
  bulk-load batches, so messages emitted during the load (e.g. from triggers
  fired via `fire_triggers`) remain retrievable via `info_messages()` after the
  operation completes. On a mid-stream failure the completed batches' INFO is
  preserved and remains retrievable alongside the returned error.
- `mssql-tds`: `BulkCopyResult::rows_affected` now reports the number of rows the
  client serialized to the wire (matching `SqlBulkCopy.RowsCopied`) instead of the
  server's `DONE_COUNT`. Fixes a doubled count on distributed engines that
  acknowledge one load with multiple `DONE_COUNT` tokens (issue #209).

- `mssql-odbc`: Entra ID credentials for service-principal and managed-identity
  authentication are now cached process-wide (keyed by tenant/authority,
  client id, and a digest of the secret, or by client id alone for managed
  identity) instead of being rebuilt for every connection. A burst of new
  connections for the same identity now triggers a single token acquisition,
  reused until near expiry, instead of one AAD/IMDS round-trip per connection —
  avoiding Managed Identity (IMDS) throttling and added login latency during
  connection-pool warm-up. A cached credential retains the secret it was built
  from for the life of the process; a rotated secret creates a new cache entry
  rather than replacing the old one.

- `mssql-odbc`: integer, float, `bit`, `decimal`, `money`, GUID and date/time
  values read as character data, binary read as binary or as hex characters,
  and strings read as `SQL_C_WCHAR`, or as `SQL_C_CHAR` when they are ASCII,
  already in the client's single-byte code page, or the client code page is
  UTF-8 (on Windows, in any client code page), are delivered without a heap
  allocation per value, through bound columns or `SQLGetData`; values read
  through `SQLGetData` keep their storage for the next row. On Windows that
  per-row allocation could make the heap re-initialize memory on every row
  once another thread shared it, roughly doubling bound fetch time with MARS
  on.

- `mssql-tds`: the row cursor parks each row it positions, through
  `next_row_cursor`, `try_next_row_cursor` or a peek past the current row, in
  the allocation the previous row finished with, so reading rows one at a
  time no longer allocates per row.

- `mssql-tds`: once a PLP value has been read to its end, the row's next
  column, or the next row when the value was the row's last column, is read
  from buffered bytes instead of through the async path, and a paused PLP
  column reuses the previous one's allocation, so reading such rows one
  column at a time no longer allocates per row.

- `mssql-odbc`: columns read through `SQLGetData` after a `MAX` column decode
  into the storage of the column's previous value, a row read only in part
  hands its storage to a later fetch, and bound columns after a `MAX` column
  are written straight into their buffers, so none of these allocate per
  row.

- `mssql-odbc`: `vector` values read as `SQL_C_CHAR` or `SQL_C_WCHAR`, bound
  or through `SQLGetData`, are written straight into the application buffer
  instead of through a `String` per value and one per element.

- `mssql-odbc`: bound `MAX` columns convert through buffers and decoders each
  statement keeps between fetches, take their encodings from the cursor's
  metadata instead of a per-fetch snapshot, and read chunks already buffered
  without entering the async runtime, so delivering them no longer
  allocates per value.

- `mssql-odbc`: `MAX` values read in chunks through `SQLGetData` reuse the
  conversion buffers and decoder the statement keeps (up to 64 KiB per
  buffer), decode UTF-16 straight into the pending text, check a Windows
  client code page for lost characters one character at a time on the stack,
  and write hex digit by digit, so chunked reads no longer allocate per
  chunk or per value. Bound `nvarchar(max)` columns read as `SQL_C_CHAR` by
  a UTF-8 client no longer allocate per chunk either.

- `mssql-odbc`: on a MARS connection, each `SQLFetch` and `SQLGetData` call
  finds its statement's session with one lookup and without SipHash, which
  removed the per-call cost MARS added to single-row fetches and
  `SQLGetData` probes.

- `mssql-tds`: on a MARS connection, request packets that the multiplexer's
  writer task sends fill the buffers of frames it already wrote instead of
  allocating one per packet; a connection keeps at most four such buffers,
  each no larger than the largest packet it carried.

- `mssql-tds`: a MARS session whose receive window grew keeps its growth in
  the session cache and is reused first, instead of being closed, so the next
  large read starts at the grown window rather than on a new session that
  ramps up from 512 KiB again. With TLS, a 1 MiB read through the primary
  client took 6.0 ms instead of 10.6 ms (7.6 ms without MARS) on SQL Server
  2025. A request on that session can buffer up to 8 MiB when read slowly;
  the cache keeps one such session, so a connection still holds at most one
  grown window.

- `mssql-tds`: on a MARS connection, a request packet that waits for SQL
  Server's send credit is written on the sending thread, with the packet after
  it, instead of being handed to the multiplexer's writer task, saving a thread
  wake per credit round trip. With TLS on SQL Server 2025, a 1 MiB batch took
  9% less time and 38% less client CPU.

### Removed

- `mssql-tds`: the public `connection::odbc_authentication_transformer`,
  `connection::odbc_authentication_validator`, and
  `connection::odbc_supported_auth_keywords` modules. The ODBC `Authentication=`
  keyword mapping, validation, and precedence resolution now live in each
  binding (`mssql-odbc` and `mssql-py-core`); `mssql-tds` retains only the
  `TdsAuthenticationMethod` seam and takes (or asks for) a token for the
  federated-auth flows.

### Fixed

- `mssql-tds`: `try_read_row_column` and `try_read_row_plp_complete` no longer
  open a non-NULL Always Encrypted `MAX` value from buffered bytes, which
  returned its ciphertext. They now leave it to `read_row_column`, which
  reports that streaming encrypted `MAX` values is not supported.

- `mssql-tds`: a piggybacked prepexec orphan is now retained when cancellation,
  a timeout, or a serialization failure prevents any send, so its release can
  be retried. Before, `execute_prepared` dropped the orphan and its cached
  handle before the first packet, leaking the server plan (#647).

- `mssql-odbc`: `SQLPrepareW` and `SQLExecDirectW` now take `TextLength` as
  `SQLINTEGER`, as the ODBC headers and msodbcsql declare it. Before, only its
  low 16 bits were kept on Windows x64: a length of 32768 or more ran empty or
  truncated text, and 65533 was read as `SQL_NTS` (AB#50015).

- `mssql-mock-tds`: a SQL batch spanning several packets is matched and
  answered once, after its last packet. Before, each packet was answered as
  its own batch (AB#50015).

- `mssql-mock-tds`: responses now decode in `Microsoft.Data.SqlClient`. The
  login SQL collation ENVCHANGE carries `SQL_Latin1_General_CP1_CI_AS`
  (`09 04 D0 00 34`), and result columns are marked nullable, as SQL Server
  marks `INTN` columns. Before, SqlClient rejected the login collation and
  read each integer's length byte as data. The mock's own error responses,
  such as for an unparsable batch, now use a little-endian ERROR token length
  and end with DONE_ERROR. Message and column-name lengths count UTF-16 code
  units, and a SQL batch whose text has an odd byte count is rejected instead
  of truncated.

- `mssql-mock-tds`: a TDS packet whose header gives a Length shorter than the
  8-byte header now closes the connection. Before, such a Login7 or request
  packet panicked the connection task, so the closed transport went
  unrecorded, or the mock answered or waited on the same bytes forever.

- `mssql-mock-tds`: a terminal error (`QueryResponse::error_only`) now ends the
  response in whichever result set of `register_result_sets` it is, with the
  set's own INFO before the ERROR and the trailing INFO of
  `register_with_trailing_info` after it. Before, a terminal error in a later
  set was ignored, and one in the first set dropped both kinds of INFO.

- `mssql-mock-tds`: an ATTENTION that reaches the mock in the same read as its
  request now cancels the request's delayed response at once. Before, it was
  answered only after the whole delay.

- `mssql-mock-tds`: an ATTENTION that cancels a request carrying
  RESETCONNECTION or RESETCONNECTIONSKIPTRAN before its response starts is now
  answered with the reset acknowledgment, ENVCHANGE type 18, ahead of its
  DONE_ATTN, as SQL Server answers it. Before, the mock dropped the
  acknowledgment with the response.

- `mssql-mock-tds`: a TDS packet whose header gives a Length longer than the
  4,096 bytes the mock negotiates now closes the connection, as one shorter
  than the header does. Before, the mock answered such a packet, or waited for
  the rest of it.

- `mssql-mock-tds`: statement-carrying system RPCs (`sp_executesql`,
  `sp_prepare`, `sp_prepexec`, `sp_cursoropen`, `sp_cursorprepare`,
  `sp_cursorprepexec`) now parse their `@stmt` parameter and match it
  case-insensitively and exact; unknown or freed `sp_execute` and
  `sp_unprepare` handles return an empty DONE; and
  `find_by_contained_utf16_text` picks the longest matching key
  deterministically. Before, every RPC substring-matched the raw body in
  `HashMap` order, so the default `SELECT 1` could shadow unregistered or
  overlapping queries such as `SELECT 10` and bind prepared handles to the
  wrong plan.

- `mssql-mock-tds`: TLS handshake output longer than one packet is now split
  into packets of at most 4,096 bytes, with EOM on the last. Before, each
  write went out as one packet of any length, and one over 64 KB wrapped its
  Length.

- `mssql-tds`: an ATTENTION that cancels a request now carries no data, as
  MS-TDS 2.2.3.1.1 requires. Before, some cancellation paths sent it with an
  empty 4-byte ALL_HEADERS.

- `mssql-tds`: a parallel TCP connect now aborts its remaining attempts when it is cancelled
  or the login deadline expires. Before, those attempts kept their sockets
  open until the OS connect timeout (AB#49293).

- `mssql-odbc`: `SQLGetConnectAttr` now writes the four-byte width of an
  integer attribute to `StringLengthPtr`, as msodbcsql does. Before, the
  caller's variable was left unchanged (AB#49293).

- `mssql-tds`: a route received over shared memory, the first transport tried
  for a local named instance, is now followed over TCP like a route received
  over any other transport. The connection previously failed with
  `Error::Redirection`. A failed routed connection now returns the target's
  error without retrying the gateway or falling back to SSRP, matching
  msodbcsql. Retries before receiving a route are unchanged.

- `mssql-tds`: the crates.io README quick start now uses the current
  `execute(sql, ())` / `on_rows()` / `next_row()` API, both feature tables list
  the `tls-schannel-direct` features, and the dependency snippet points at
  `0.3`. The bulk copy docs now show `BulkLoadRow` and
  `write_to_server_zerocopy` instead of the removed `BulkCopyRow` and
  `write_to_server`. docs.rs now also builds the Windows target, and broken or
  private intra-doc links no longer render as dead text. The `mssql-mock-tds`
  README examples use the current `create_client` and `execute` signatures.

- `mssql-tds` and bindings: an `IMAGE` value with a present text pointer and a
  zero payload length now decodes as empty instead of NULL (AB#49220). In the
  legacy LOB wire format NULL is a zero *text-pointer* length; the decoder
  treated any zero *data* length as NULL, so a present but empty value was
  reported as NULL. `TEXT`/`NTEXT` already made this distinction, so only
  `IMAGE` was affected. This changes what consumers see for an empty `IMAGE`:
  `mssql-odbc` reports indicator `0` rather than `SQL_NULL_DATA` (matching
  msodbcsql), `mssql-py-core` returns `b""` rather than `None`, and `mssql-js`
  returns an empty `Buffer` rather than `null`. A genuine NULL is unchanged.

- `mssql-odbc`: a statement that finds a shared, non-MARS connection in use now
  always fails with `HY000` "Connection is busy with results for another
  command", matching msodbcsql. Racing a cursor close or a connection-scoped
  operation (`SQLEndTran`, autocommit/isolation/catalog changes, the
  `SQL_USER_NAME` lookup) could instead report "No active TDS client", which
  applications do not retry (AB#49225).

- `mssql-tds` / `mssql-odbc`: a character with no representation in the narrow
  encoding a value is sent in is now replaced with `?` instead of being
  rewritten as markup. `encoding_rs` implements WHATWG form-submission
  semantics, so `Encoding::encode` substitutes a decimal numeric character
  reference — `U+65E5`
  became the eight ASCII bytes `&#26085;` — and both narrow encoders only logged
  a warning, so the server stored markup instead of text, one character counted
  as eight against the column's declared length, and the application saw success.
  The two Latin-1 fallbacks in the parameter serializer (no known collation, and
  an LCID this crate does not map) already substituted `?` and keep doing so.

  The single `?` matches msodbcsql, which converts with `WideCharToMultiByte` /
  `iconv` and takes the code page's default character, and matches SQL Server's
  own `CAST(N'…' AS varchar(n))`. One substitute byte per UTF-16 code unit, so
  an astral character yields two, matching `WideCharToMultiByte` and SQL Server;
  msodbcsql's glibc leg emits one byte instead, recorded as parity deviation 21.
  As in msodbcsql, the substitution is not an error and is silent by default.

  An application that needs to know can set the `SQL_COPT_SS_WARN_ON_CP_ERROR`
  (1243) connection attribute to `SQL_WARN_YES`, which reports SQLSTATE `01000`
  *"Warning: Code page translation caused loss of data"*. The call that carries
  the diagnostic is the one that completes the parameter: `SQLExecute` /
  `SQLExecDirect` return `SQL_SUCCESS_WITH_INFO` for a materialized value, while
  a value streamed with `SQLPutData` leaves those returning `SQL_NEED_DATA` and
  the warning arrives on the final `SQLParamData` — a diagnostic posted on the
  `SQLPutData` that produced the loss would be cleared by the next call on the
  handle. Values outside `SQL_WARN_NO` / `SQL_WARN_YES` are rejected with
  `HY024`, as msodbcsql rejects them. It reports the conversion *this driver*
  performs, using the collation the parameter carries (the connection's
  negotiated database collation); the destination column is not known at that
  point, so a column collated differently from the database can still lose
  characters in the server's own conversion without this firing.

  msodbcsql owns the attribute but consults it only on the retrieval direction
  (output parameters and columns); this driver applies it to parameters, which
  is where its own loss occurs — `SQL_C_CHAR` is UTF-8 here, so a fetch can
  always represent whatever the server sent. Recorded as parity deviation 22,
  alongside 21 for the best-fit mapping msodbcsql performs and this driver does
  not.

  Bulk copy shares the same encoder and substitutes on the same terms. Its
  messages also carry the flag, so `TdsClient::take_code_page_conversion_loss`
  reports a bulk substitution rather than silently answering `false`.

  New `mssql_tds::datatypes::sql_string::NarrowEncoded` (returned by the now
  loss-reporting `encode_narrow`) and `NARROW_SUBSTITUTE_BYTE` (the byte written
  in place of an unrepresentable character; whether a substitution happened is
  reported by `NarrowEncoded::had_loss` and the connection's loss flag, not by
  inspecting the bytes, since a literal `?` is the same byte),
  `TdsClient::take_code_page_conversion_loss` /
  `note_code_page_conversion_loss`, and
  `StreamingBulkLoadWriter::code_page_conversion_loss`.

- `mssql-odbc`: NULL values returned through `SQLGetData`, bound columns, and
  output parameters now leave character output buffers untouched instead of
  writing a terminator. Applications should use the `SQL_NULL_DATA` indicator
  to distinguish NULL from an empty string (#555).

- `mssql-odbc`: `SQL_ATTR_QUERY_TIMEOUT` is now enforced for the implemented
  catalog functions (`SQLTables`, `SQLColumns`, `SQLPrimaryKeys`,
  `SQLForeignKeys`, `SQLSpecialColumns`, `SQLStatistics`, `SQLProcedures`),
  `SQLGetTypeInfo` and `SQLDescribeParam`. These passed a hard-coded "no
  timeout" to both their pre-execute steps and the RPC itself, so a configured
  timeout bounded nothing — including the row reads on the result set they
  open, because the budget is carried on the connection for the lifetime of the
  batch. A blocked catalog query could therefore wait forever where msodbcsql
  returns `HYT00`. msodbcsql runs these through `SQLExecDirectW`
  (`sqlcdd.cpp:1866`, `:2239`) and `AutoFillIPD` (`sqlcdesc.cpp:9379`), all
  applying the same statement timeout; the ODBC reference also documents
  `HYT00` for every catalog function and `SQLGetTypeInfo`, naming this
  attribute as its source. `0` (the ODBC default) still means unlimited.

- `mssql-odbc`: the `APP` connection-string keyword is now sent as the TDS login
  application name. It was recognized but ignored, so `APP_NAME()` reported the
  default `TDSX Rust Client` value without warning that `APP` had been dropped.

- `mssql-tds`: LOGIN7 record sizing now includes the optional change-password
  value, preventing a caller-supplied value from making the declared packet
  length shorter than the serialized payload.

- `mssql-tds`: idle connection resiliency (transparent session recovery) now
  works end to end. The client-side gate that authorizes a reconnect is now set
  from the server's `FEATUREEXTACK` acknowledgment — previously it was only ever
  set in tests, so reconnect never ran in production despite being negotiated on
  the wire. The recoverable session-state baseline the server sends in that
  acknowledgment is now parsed and replayed in the reconnect `LOGIN7`, which the
  server previously rejected as incomplete (error 17897, state 81).

- `mssql-tds`: reading a fixed-width value that straddles a TDS packet boundary
  could return bytes from the wrong place or panic. The readers checked for
  sufficient buffered data with an `if` and read a single further packet, but a
  value can span more than two packets (and a packet can carry fewer bytes than
  the value needs), so the read proceeded against a still-short buffer. The
  check is now a loop that reads until the whole value is buffered. Affects all
  13 fixed-width readers on `TdsPacketReader`.

- `mssql-tds`: `read_varchar_u8_length` truncated strings of 128 characters or
  more, and `read_varchar_u16_length` strings of 32768 or more. The character
  count was doubled to a byte count *before* being widened to `usize`
  (`(length << 1) as usize`), so the shift overflowed the narrow type and
  silently wrapped — a 200-character string asked for 144 bytes. The widening
  now happens first (`(length as usize) << 1`).

- `mssql-tds`: a payload-free TDS packet without the end-of-message flag is now
  rejected as a protocol error. Such a packet is malformed — it neither carries
  payload nor terminates a message — but was previously consumed as a
  zero-length packet. Empty end-of-message packets remain legal.

- `mssql-odbc`: a data-at-execution (`SQLPutData`) character parameter whose C
  type and declared SQL type disagreed on wideness — most commonly
  `SQL_C_WCHAR` streamed against a narrow `SQL_VARCHAR`/`SQL_LONGVARCHAR`,
  which is how mssql-python binds every ASCII string parameter once it exceeds
  the ~4000-character inline threshold — was rejected outright with `HYC00`
  ("Parameter conversion not yet implemented") instead of being bound.
  `SQLPutData` cannot transcode a chunk in isolation, since a multi-byte
  character can straddle two calls, so such a parameter's chunks are now
  buffered instead of streamed untranscoded, and the complete value is
  transcoded once, as a whole, when `SQLParamData` closes it.

- `mssql-odbc`: `SQL_ATTR_QUERY_TIMEOUT` is now enforced (AB#46385). Previously
  it was stored and reported back but silently ignored by `SQLExecute` and
  `SQLExecDirectW`, so a statement blocked server-side (e.g. behind another
  session's row lock) had no client-side escape hatch and could wait
  indefinitely even with a timeout configured. A non-zero value now bounds the
  wait — including the implicit transaction begin and deferred `sp_unprepare`
  that can run ahead of the statement itself — and on expiry the driver sends
  `ATTENTION` and reports `HYT00`, matching msodbcsql. `0` (the ODBC default)
  remains unlimited. Motivated by issue #439, though that report's own
  reproduction never sets `SQL_ATTR_QUERY_TIMEOUT` and so is not itself
  resolved by this change; see the issue for the still-open live-server
  investigation.

- `mssql-tds`: TCP connect no longer resolves the server hostname with the
  blocking `std::net::ToSocketAddrs`. That call never yields to the async
  runtime, so a slow or unresponsive resolver silently escaped the
  `ConnectTimeout`/`LoginTimeout` deadline that wraps the rest of the connect
  sequence — on `mssql-odbc`, whose `SQLDriverConnectW` drives this via
  `block_on` on the calling thread, this could hang the caller (and, since
  ODBC is a blocking API, the whole calling process) indefinitely instead of
  failing within the configured timeout. Resolution now goes through
  `tokio::net::lookup_host`, the same async primitive already used for SSRP
  instance lookups, so it is a genuine, cancellable `.await` point instead of
  a blocking one. `parallel_connect` (`MultiSubnetFailover`) now also folds
  DNS resolution into the single overall deadline its `timeout_ms` already
  documents, instead of only timing the connection race that follows it, and
  idle-connection reconnect (`TdsClient::reconnect`) now wraps each attempt's
  full connect (DNS through login) in the attempt's remaining budget instead
  of only capping the post-resolution TCP connect step.
