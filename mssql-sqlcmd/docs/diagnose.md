# sqlcmd diagnose

`sqlcmd diagnose [-S <server> | -D -S <dsn>] [-U <login> -P <password> | -E | -G [-U <login> -P <password> | -P <token-file> | -E]] [-d <database>] [-N[s|m|o]] [-C] [-F <certificate-name>] [-l <seconds>] [-K ReadOnly] [-M] [-a <packet-size>] [-A] [-H <workstation>] [-J <file>] [--depth <depth>] [--local-detail] [--format json]`
checks, from the bottom up, that a connection can be made, and when it cannot,
where and why. It follows the diagnostic depths of the sqlcmd specification;
each includes the ones before it, and the deepest is the default:

| Depth (`--depth`) | Checks |
|---|---|
| `connectionInput` | the settings sqlcmd resolved and where each came from (a command-line option, an environment variable, an ODBC data source (DSN) given with `-D`, or the default); the server given to `-S`, or the one the DSN names, checked with the client's rules; with `-G -P <token-file>`, the access token file, read as sqlcmd reads it; local findings for an instance name with a port, for `-F` with `-C`, for a DSN that names no server, for a login that a DSN's `Trusted_Connection=yes` leaves unused, and for `-A` where it makes no dedicated administrator connection (with `-D`, or with a protocol prefix, a pipe path or a port in `-S`); `-M` with named pipes, shared memory or the dedicated administrator connection, which the client refuses, is `diagnosed`; no name resolution, SQL Server Browser query or connection, though the access token file is read from the path given, which can be on a network share |
| `endpointResolution` | the client resolves the host name and asks SQL Server Browser for a named instance's port (never guessing 1433), then stops |
| `networkReachability` | the client also opens its transport: a TCP connection to the first resolved address that accepts, and to every address after it, or a pipe; then it stops |
| `connectionAttempt` | the client also logs in, with its pre-login, TLS and login phases |
| `sessionValidation` | a minimal query on the new session: the engine edition and the server's UTC clock |

Checks run best effort: a failed check skips only what needs its result, and
each skipped check names what blocked it. In the JSON report a skipped check
gives its `reason` (`blockedByPrerequisite`, `explicitPortRequired`,
`notApplicable`, `canceled`, `notSupported`), the check that blocked it as
`blockedBy`, and a `detail` in words (none for `blockedByPrerequisite`). A
check that is `notSupported` could not be completed because diagnose lacks
what it needs; it keeps the phases it went through, and the run is
`partial`.

With `-G` (Microsoft Entra authentication), diagnose takes the method sqlcmd
selects, and names it as sqlcmd's `--format json` does: `-G` with `-U` is
`ActiveDirectoryPassword`, `-G -P <file>` without `-U`
`ActiveDirectoryAccessToken`, and `-G` without `-U` or `-P`, or `-G -E`,
`ActiveDirectoryIntegrated`, with the authentication's source `-G`. With
`ActiveDirectoryIntegrated`, the driver sqlcmd uses logs in with Microsoft
Entra when the server's pre-login answer requires it on an encrypted
connection, and otherwise with Windows authentication (Kerberos elsewhere).
The report keeps the selected method apart from how the login authenticated:
the connection attempt's `authenticationUsed` (`entra`, or `windows` or
`kerberos`), set only by the attempt that decides the result, and only once
the login goes on to authenticate: a login whose TLS handshake failed sent
nothing to authenticate with, and has none. sqlcmd's driver shows it only by
its own error getting a Microsoft Entra token (`FA004`): ODBC Driver 18 does
not report how such a login authenticated, so a login it made says so in a
limitation. When the driver's attempt fails without showing it, the
diagnostic client's attempt, which chooses the same way, gives the server's
answer (`fedAuthRequired`) and an informational finding names the choice, as
evidence, without `authenticationUsed`; it is the one login the client makes
after a refused login, as it sends no password. Without sqlcmd's driver, the
client makes that choice itself: with Windows authentication it logs in as for
`-E`, with the same Kerberos evidence, and with Microsoft Entra it acquires the
token itself, as described below.
Connection input reads the access token file as sqlcmd
does, its bytes as they are (up to sqlcmd's 1 MiB), and the client sends them
as the token: a file that is missing (`accessTokenFileNotFound`), cannot be
read (`accessTokenFileUnreadable`), is too large (`accessTokenFileTooLarge`)
or is not UTF-16LE text (`accessTokenFileNotUtf16`), the form in which sqlcmd
passes the token to the driver, is `diagnosed` with
`client.inputConfiguration`, and the file is not named. The path is opened as
given, so a file on a network share (a UNC path on Windows, or a network file
system) is read over the network. The file is read on a thread of its own
within the time limit (`-l`), which connection input then reports as its
`deadlineMs`, its `durationMs` counting the read: a file not read in time,
such as a pipe no one writes to or a share that does not answer, is
`inconclusive` (`accessTokenFileTimedOut`), and a cancel is seen during the
read. The
server's rejection of an Entra login is `diagnosed` with
`security.authentication.entra` and `"entraStage": "serverRejection"`. When
sqlcmd's driver cannot get the token (its error `FA004`), the connection
attempt is `diagnosed` with `security.authentication.entra` and
`"entraStage": "tokenAcquisition"`; the driver's error does not tell
acquiring the credential (a password, the Windows sign-in or a Kerberos
ticket) apart from requesting the token, which a limitation says.
When sqlcmd's own driver makes the connection attempt (`driver_connect`), it
logs in with Microsoft Entra as a normal run does, and the diagnostic client's
login after a driver failure is evidence only: with `ActiveDirectoryAccessToken`
it sends the token, and with `ActiveDirectoryPassword` it gives the pre-login
and TLS phases.

diagnose acquires a Microsoft Entra token itself for `ActiveDirectoryIntegrated`
(`-G` without `-U` or `-P`, or `-G -E`, once the server requires Microsoft
Entra on an encrypted connection) and for the methods a data source's
`Authentication` keyword names, which the caller passes as their own kinds
(`MSSQL_SQLCMD_AUTH_ENTRA_SERVICE_PRINCIPAL`, `..._MANAGED_IDENTITY` and
`..._INTERACTIVE`):

| Method | Credentials | How the token is acquired |
|---|---|---|
| `ActiveDirectoryServicePrincipal` | `UID` is the application's client id, `PWD` the client secret | the Azure SDK, with that identity |
| `ActiveDirectoryManagedIdentity` (`ActiveDirectoryMsi`) | `UID`, when there is one, is the client id of a user-assigned identity | the Azure SDK, from the identity of the Azure host diagnose runs on |
| `ActiveDirectoryIntegrated` | none | Windows: `mssql-auth.dll`, as the logged-on account; elsewhere: the Kerberos ticket of the user (`kinit`) exchanged through the tenant's ADFS |
| `ActiveDirectoryInteractive` | `UID`, when there is one, starts the sign-in window | Windows: `mssql-auth.dll`'s sign-in window, which has to be completed within the time limit (`-l`, 8 seconds unless given); elsewhere, as in the ODBC driver, as `ActiveDirectoryIntegrated` |

The credential providers are the ones `mssql-tds` shares behind its
`azure-authentication` feature, which `mssql-sqlcmd` enables: there is no
default credential chain, each method uses exactly the identity it names, and a
token is requested only when the server asks for one during login. On Windows
the integrated and interactive methods need `mssql-auth.dll` in `System32`,
which the library does not install; managed identity works only where the
host has one. When sqlcmd's own driver made a connection attempt, the
interactive sign-in window (Windows only) is not shown a second time as evidence
after the driver's failure; the other methods acquire a token again for that
evidence login. A token the provider cannot give ends the login there: the
client does not go on to the next transport with it, which would ask again.

A login ends on the client when the provider cannot give the token: the
connection attempt is `diagnosed` with `security.authentication.entra`
(`security.authentication.entra` and the Kerberos area together, off Windows,
for an interactive request, which is then an integrated one) and
`"entraStage": "tokenAcquisition"`, the authentication outcome is `failed`, and
a finding says that diagnose's own connection could not get the token for the
method. The provider's error is not reported, as no client library's text is:
it can name the tenant, the application or the account, and it does not say
which step failed. A limitation says so. No token, secret, client id or
account is ever reported.

`ActiveDirectoryPassword` has no credential provider yet. With it, and without
sqlcmd's driver, the client goes as far as the server's request for a token,
after pre-login and TLS; the connection attempt is then `skipped`
(`notSupported`), with an informational finding that the server asked for a
token, the authentication outcome is `notEvaluated`, and the run is `partial`.
No token, password or authority the server names is reported. A caller that
passes the keywords above as `MSSQL_SQLCMD_AUTH_OTHER`, as before, keeps the
report that does not evaluate the method.

The library request can describe settings resolved from an ODBC data source
(DSN), including `dsn` source labels and local findings for a missing DSN,
a DSN without a server, or a login ignored by `Trusted_Connection=yes`.
The caller must supply those resolved settings; the library does not read
`odbc.ini` itself. On Linux and macOS, native sqlcmd resolves the DSN given
with `diagnose -D -S <dsn>` and passes its settings to the library.
DSN connections outside `diagnose` are unaffected. On Windows, native
sqlcmd treats `-D` as obsolete. Native diagnosis also refuses, until it passes
`MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED`, `-G` without `-U` or `-P`. Command-line `-K`,
`-M` and `-J` are supported through the request fields below.

Native diagnosis rejects password-change switches `-z` and `-Z` before
connecting. Password changes remain available outside `diagnose`.

The connection options `-K` (application intent), `-M` (MultiSubnetFailover),
`-a` (packet size), `-A` (dedicated administrator connection) and `-H`
(workstation name) are part of the request (`application_intent`,
`multi_subnet_failover`, `packet_size`, `dedicated_admin`,
`workstation_name`, each with its `*_source`), appended to the C request
struct: a caller that leaves them zeroed gets the defaults and today's report.
The diagnostic client applies them as sqlcmd's driver does: `-K ReadOnly` and
`-H` go in its login, `-a` sets its packet size (512 to 32767 bytes, as `-a`
takes it; another value is an invalid argument), and `-A` puts `admin:` before
the server, as sqlcmd does, so the connection is checked as `admin:` is (port
1434, or a named instance's DAC port from SQL Server Browser); with `-D`,
whose data source names the server, sqlcmd does not add it.
`-M` connects over TCP only, so a server without a prefix is checked over TCP
(connection input reports `tcp`, not `auto`); the diagnostic client still
connects to the addresses one at a time rather than all at once, which a
limitation states once it connects (when sqlcmd's own driver made the
connection attempt, the limitation is about the diagnostic client's evidence
only, since the driver used `-M`). The text report's depth line names each
option given (`; read-only application intent`, `; MultiSubnetFailover`,
`; packet size <n> bytes`, `; dedicated administrator connection`,
`; workstation <name>`), with where it came from under connection input; the
JSON report's `connection` carries `applicationIntent`, `multiSubnetFailover`,
`packetSize`, `dedicatedAdminConnection` and `workstationName`, each left out
at its default, and connection input's `sources` their origins. The server is
reported as given to `-S`.

An explicitly empty `-H` remains empty, distinct from an omitted workstation
name; callers preserve that distinction with `workstation_name_source`.

A data source (`-D`, Linux and macOS) can also supply `ServerSPN`,
`AttachDBFileName`, `ServerCertificate` (sqlcmd's `-J` is the same setting),
`Failover_Partner`, `IpAddressPreference` and `TransparentNetworkIPResolution`.
They are part of the request (`server_spn`, `attach_db_file`,
`server_certificate`, `failover_partner`, `ip_address_preference` and
`transparent_network_ip_resolution`, each with its `*_source`), appended to the
C request struct like the options above. The diagnostic client applies the
first three and `ip_address_preference` as the driver does (its SPN for
Kerberos, as given and not derived from the endpoint; the database file in its
login; the certificate file it must match; the order it tries addresses in,
IPv4 first when the data source gives none, as the driver does); without the
others it keeps its own defaults.
`Failover_Partner` and `TransparentNetworkIPResolution` are reported but not
modeled: `mssql-tds` does not fail over to a partner, and omits
TransparentNetworkIPResolution on purpose (`mssql-odbc` parity decision 35), so
a limitation says the diagnostic client's evidence differs from the driver's when
the data source enables the setting. Unset, the driver uses it by default and the
diagnostic client does not; no limitation is stated then, since the data source
did not ask for it. Disabled, both connect without it.
The native ODBC driver on Linux and macOS, where a data source is read, does
not support `Failover_Partner` (database mirroring), so the limitation does not
claim the driver fails over. File paths (`AttachDBFileName`,
`ServerCertificate`) are shown as `file-1`, `file-2` unless `--local-detail` is
given. The certificate file is read first, off the attempt's thread and within
the time limit, where the client makes a TLS handshake (`connectionAttempt` and
deeper, or `networkReachability` with Strict encryption); one that is larger
than 1 MiB, is not a regular file or a directory (a pipe, say), or does not
answer in time is not given to the diagnostic client, and a limitation says so.
A directory or a missing file is given to it, which reports it at once. The
text report's depth line names each (`; SPN <spn>`,
`; database file <file>`, `; server certificate file <file>`,
`; failover partner <name>`, `; IP address preference <value>`,
`; transparent network IP resolution enabled|disabled`); the JSON `connection`
carries `serverSpn`, `attachDbFile`, `serverCertificate`, `failoverPartner`,
`ipAddressPreference` and `transparentNetworkIpResolution`, left out when not
given, and connection input's `sources` their origins.
`RegPrecedence` remains refused by native diagnosis. It is an unresolved
limitation, tracked under work item 50978, not an approved exception:
`RegPrecedence=Yes` lets data source keywords
override sqlcmd's own connection settings, which diagnose does not reproduce.

A data source can also set a login method from outside the modeled ones
(`Authentication`, e.g. `ActiveDirectoryDeviceCode`) and a client certificate
(`ClientCertificate`, mutual TLS). The library can now report either, say
what diagnose does not do for it, and does not try to evaluate it (work item
50978). Native sqlcmd still refuses these data sources until its own change
passes the request fields below: that integration is separate and pending.

- `authentication` `MSSQL_SQLCMD_AUTH_OTHER` with `authentication_name`
  (required: not empty, not only whitespace; surrounding whitespace is
  trimmed and the name is reported trimmed) is the method's name; the name of
  a method the library
  evaluates (`SqlPassword`, `ActiveDirectoryPassword`,
  `ActiveDirectoryIntegrated`, in any case) is invalid with it
  (`MSSQL_SQLCMD_INVALID_ARGUMENT`): the caller passes those as their own
  `authentication` values. Its source is
  `authentication_source` (the data source) and `authentication_source_name`.
  The depth line, the login line and the JSON `login.method` name it. The
  library makes no login of its own with it, not even to compare with a
  failed driver connection, and assumes nothing about `user` and `password`
  (they may be absent, are ignored and never shown). A limitation says that
  diagnose does not test the method itself and that sqlcmd's own connection
  attempt (`driver_connect`) shows whether it works. A refused
  login is placed in the driver or the server, undetermined, since the
  method's own area is not modeled. Without `driver_connect` the checks go as
  far as the transport (nothing is sent on it), the connection attempt is
  `skipped` as `notSupported`, and the execution is `partial`.
- `authentication` `MSSQL_SQLCMD_AUTH_ENTRA_SERVICE_PRINCIPAL`,
  `MSSQL_SQLCMD_AUTH_ENTRA_MANAGED_IDENTITY` and
  `MSSQL_SQLCMD_AUTH_ENTRA_INTERACTIVE` are the data source's
  `ActiveDirectoryServicePrincipal`, `ActiveDirectoryMsi` and
  `ActiveDirectoryInteractive`, which the library evaluates: the client
  acquires the token itself (see above). `user` and `password` are the data
  source's `UID` and `PWD`: both are required with a service principal (the
  client id and the secret); a managed identity takes the `UID` as the client id
  of a user-assigned identity and an interactive sign-in as the account to
  start with, both optional, and neither uses `password`. The values are
  never shown, and the secret is forgotten once the login is made. The
  keywords are still accepted with `MSSQL_SQLCMD_AUTH_OTHER`, which keeps the
  report that does not evaluate them, so a caller built before these kinds
  keeps its behavior; only a caller that passes the new kind has the method
  evaluated.
- `client_certificate_set` (0 or 1, never the value, which can carry the
  private key's password; the data source is its source, so it needs a found
  `dsn_status`) makes the diagnostic client skip every TLS handshake of its
  own: the extra `DiagnosticStop::Tls` connection and the login of the
  diagnostic client after a driver failure, which needs the handshake. No
  pre-login or TLS timing and no certificate details are reported from the
  client, and nothing but the transport reaches the server. A limitation says
  that diagnose cannot present a client certificate and so ran no TLS check of
  its own, and that sqlcmd's own connection attempt shows whether the
  connection works; the report names the key
  `ClientCertificate`, never a value. With strict encryption (TDS 8.0)
  opening the transport includes the handshake, so the network checks still
  make one, without the certificate; a second limitation says so, and no
  certificate details are reported from it. Without `driver_connect` the
  connection attempt is `notSupported`, as above.

Report messages speak from the user's point of view: "sqlcmd's own
connection" is the connection sqlcmd makes for a query (made through the ODBC
driver), and "diagnose's own check" or "a separate connection made by
diagnose" is the extra evidence connection (made with `mssql-tds`); the
two stay distinguishable, as the specification requires, without naming the
components. A driver's or a server's own error text is quoted as it is. A
failure of diagnose's own checks is worded from its type, never from the
client library's text: a TLS failure reads "The TLS handshake failed: the
server's certificate chain was issued by an authority that is not trusted
(SEC_E_UNTRUSTED_ROOT)." (one sentence per kind of failure, and the platform's
symbolic status, when the library gives one, in parentheses); the Connection
attempt row says "TLS failure: untrusted certificate chain" (for a pinned
certificate that differs from the server's, "TLS failure: certificate differs
from the certificate file", and for no certificate, "TLS failure: no server
certificate presented", though their JSON `tlsFailure` is also `trustChain`; and, on macOS,
for a certificate valid for longer than its trust policy allows (more than 825
days, or 398 for one from a root that ships with macOS), "TLS failure:
certificate valid for longer than allowed" with `trustChain` too and the
status's name `errSecCertificateValidityPeriodTooLong` as the record's `code`); a
server certificate file that could not be read reads "the server certificate
file that was given could not be read: <the operating system's reason>"; the operating
system's own message is shown without Rust's `IO error:` and `(os error N)`
wrappers (the number is in the record's `osError` and the Errors line's
`system error`); an I/O error the client library builds itself, not the
operating system, is worded plainly too ("the LocalDB instance could not be
started", "LocalDB could not be loaded on this computer", or, for any other
text that names a library function or a hex code, "an input or output operation
failed"); no platform function name, hex status or type name reaches
the text report. A LocalDB start or query failure with a documented status a
user can act on gets that status's sentence instead ("the LocalDB instance
does not exist; check the instance name"), and the JSON record's `code` is the
status's name (`LOCALDB_ERROR_UNKNOWN_INSTANCE`); other statuses keep the
generic sentence, and `code` is `failed`. The JSON report keeps
`tlsFailure` and its `phases` as they
are, and its `text` of an `error` has the same plain wording for the records of
diagnose's own checks (`tls`, `client`, `sspi`, `gssapi`), with the platform's symbolic status of a TLS failure, when the
library gives one, in the record's `code` (`SEC_E_UNTRUSTED_ROOT`); no string
anywhere in the JSON carries the library's text. A period is never added after
a URL a message ends with.

Both limitations are stated once the checks they concern are asked for (the
connection attempt, or with strict encryption the network checks), in the
`limitations` of the text and the JSON report, which carry the same prose.
`contractVersion` stays `1.0`.
Certificate and redirect evidence comes from the diagnostic client (`mssql-tds`),
never from the ODBC driver, which reports only its result. When the driver
fails after its transport opened, the client's own attempt provides it, except
where it would only repeat what the driver did: after a refused login or
database (an error SQL Server itself sent, such as 18456 or 4060) no second
login is made, and for a login method diagnose does not model (a data source's
`Authentication` passed as `MSSQL_SQLCMD_AUTH_OTHER`) it makes none. Then, as after a driver success,
the certificate and the pre-login and TLS times come from the one more
connection described below, which goes only as far as the TLS handshake and
never logs in, whatever the driver failed with, once the TCP connection was
reached. The failure's classification, findings, errors and exit code are
unchanged, and no connection is made when the TCP connection was not reached,
when the driver could not be loaded or after a cancel. When that handshake
itself fails or runs out of time, after a driver failure or a success alike,
the connection attempt gets one informational finding ("A TLS handshake made
by diagnose itself did not complete: <the client's reason>." or "... did not
complete within the time limit."), which claims no cause and does not change
the driver's result; the reason is quoted, so it is flagged for review before
sharing. None is added when the handshake is not made (Strict encryption, a
client certificate, a cancel) or when the connection attempt already reports
the failed handshake. When the driver connects over TCP, the certificate is the one the client's
preliminary attempt saw (with Strict encryption its transport includes the
handshake) or, when it saw none, the one from one more connection that goes
only as far as the TLS handshake (`DiagnosticStop::Tls`) and never logs in, so
no credentials are sent. It is reported on the connection attempt. It is that
handshake's, not necessarily sqlcmd's connection's: a server that routes logins
elsewhere, as an Azure SQL gateway does, may have ended sqlcmd's connection on
a server with another certificate, and redirect evidence needs a login, so a
driver success has none. A server that does not encrypt has no certificate to report, and on macOS a
Strict connection over TCP reports the certificate only when it is pinned
(`ServerCertificate`),
and when the driver connects over a named pipe or shared memory none is
reported, since the TCP path is not its path. The same extra connection supplies
the connection attempt's pre-login and TLS times (as a limitation says, the
client's measurement, not the driver's);
they are omitted when the handshake did not complete and with
Strict encryption, where no extra connection is made. The extra connection is evidence
beyond the driver's own attempt (spec FR-065, pending approval under 49434).
ODBC error-chain entries retain nonzero signed native codes as `nativeError`;
`number` remains the unsigned SQL Server number when available. The clock
offset uses the minimal query's midpoint derived from callback entry and its
connection/query durations, excluding disconnect and result-cleanup time.

Connection input reports, without any network call, the option combinations
native sqlcmd accepts but its driver refuses or that do not do what they ask:

- `-M` (or a DSN's `MultiSubnetFailover=Yes`) with named pipes (`np:` or a
  pipe path), shared memory (`lpc:`) or the dedicated administrator connection
  (`admin:` or `-A`): MultiSubnetFailover connects only over TCP, and the ODBC
  driver, as the client, refuses the others. Connection input is `diagnosed`
  (`error`: `multiSubnetFailoverNeedsTcp`, `client.inputConfiguration`), with
  a confirmed finding, and the checks after it, sqlcmd's own driver connection
  included, are skipped.
- `-A` with `-D`: sqlcmd gives its driver the data source, so `-A` is ignored
  (informational finding).
- `-A` with a protocol prefix in `-S` (`tcp:`, `np:`, `lpc:`, `admin:`): sqlcmd
  makes it `admin:<prefix>:...`, and the client takes the prefix as part of
  the server name; with a pipe path the client opens the pipe instead; with a
  port the client refuses it, since the dedicated administrator connection
  takes none (informational findings; the checks then show the outcome).

Combinations sqlcmd itself refuses (`-E` with `-U` or `-P`, `-a` outside 512 to
32767, `-l` outside 0 to 65534) never reach diagnose. Others are not reported
because no local rule decides them: `-M` with a named instance (the driver
supports it), `-K ReadOnly` with `-A` (read-only routing is the server's), an
empty `-H` (the driver sends it as given), and `-C` or `-F` with `-No` (they
take effect only when the server forces encryption).

A named instance whose port SQL Server Browser does not give (no usable port
in its answer, for `tcp:host\instance` an answer that lists only a pipe
included; no answer; or a request this computer would not send) is not
tried on port 1433 or any other port. At `endpointResolution` and every deeper
depth, the `instanceResolution` check reports the Browser's `result`, carries
`"requires": "explicitPort"`, and its finding asks for the instance's port as
`-S <host>,<port>`. The checks that need the port (`tcpConnect` and the ones
after it, `connectionAttempt` and `sessionValidation` included) are skipped with
`"reason": "explicitPortRequired"` and
`"blockedBy": "instanceResolution"`, and sqlcmd's own driver is not asked to
connect: no connection attempt is made without a confirmed port. (A Windows
client given no protocol prefix goes on to the instance's named pipe, which
needs no port, so the driver's own attempt is still made there.) The outcome
follows the checks that ran: `issueDetected` when the Browser's answer had no
usable port, `inconclusive` (exit code 2) when it gave no answer. A pipe instance (`np:`) has no port to
give: the checks after it are `blockedByPrerequisite`. That includes an answer
that lists no pipe (`"result": "noTcpPort"`, no usable endpoint): as SNI does,
the client opens only the pipe the Browser listed, on the server as given (or
`.` for this computer) rather than the machine name in the answer, and never
falls back to the instance's standard pipe. A listed value that is not a pipe
path (`\\machine\...`, with backslashes), such as one with forward slashes,
which Windows would open on the machine it names, fails the lookup as an
answer that could not be parsed (`invalidResponse`), as SNI fails it,
whenever the client would open that pipe (`np:`, or without a prefix). When the Browser gave
the port but the time limit was spent before the client tried it, `tcpConnect`
is `inconclusive`, with `"result": "notAttempted"` and the time-limit error;
likewise for the pipe the Browser's answer pointed to (`np:`, or without a
prefix an answer with only a pipe), named by `transport` and `pipe`.

A request carries the instance name in the system code page (the ANSI code
page on Windows, UTF-8 elsewhere), at most 32 bytes of it. A longer name, for
a named instance or its dedicated administrator connection, is not sent:
`instanceResolution` is `diagnosed`, with `"result": "instanceNameTooLong"`
and `client.inputConfiguration`, its finding gives the limit and says no
request was sent, no port is asked for, and the checks after it are
`blockedByPrerequisite`. Its errors read as the driver words a failed lookup
(SNI's error 26, or 43 for a dedicated administrator connection).

A dedicated administrator connection (`admin:` or `-A`) to a named instance
gets its port from SQL Server Browser's DAC request, as the client does:
`instanceResolution` carries `"browserRequest": "dac"`, and the instance's
own port is never used. `admin:` takes no port, so none is asked for when the
Browser gives none (no answer, or an answer that is not a DAC port,
`invalidResponse`); the checks after it are `blockedByPrerequisite`. A
default instance's connects to port 1434 and, when that does not connect,
asks the DAC request for `MSSQLServer` (reported without an `instance`):
another port is the TCP path, with port 1434's errors (its connects', and its
resolver's when it failed, whether or not the DNS cache then gave addresses)
kept, superseded; port 1434 again ends the attempt, with a confirmed finding.
A request that gave no port ends it as well: the connection attempt and the
checks after it are `blockedByPrerequisite`, with
`"blockedBy": "instanceResolution"`, and `tcpConnect` reports port 1434's
connects. When port 1434's resolver failed (its name did not resolve, or the
client went on with addresses its DNS cache kept) and the request, which
resolves without the DNS cache, resolved the name, that failure is kept,
superseded, and `nameResolution` is the request's, or on another port that
port's own; `tcpConnect` still reports the connects made with cached
addresses. Without them, a request that gave no port blocks `tcpConnect` too,
and one that gave 1434 again leaves the name that did not resolve as port
1434's failure, which `nameResolution` reports.
Their errors read as the driver words them: a DAC request that gave no port as
SNI's error 43, port 1434's failure, refused or a name that did not resolve,
as its error 42 with that failure's code. A DAC refused away from the loopback
address adds a suspected finding: unless the server's `remote admin
connections` option is on, it accepts the DAC on the loopback address alone.

A pipe given directly (`np:`, `lpc:`, LocalDB) that does not open is
reported at `networkReachability` by `tcpConnect`, the reachability check,
which names the transport (`transport`, `pipe`) instead of a port:
`diagnosed` when the operating system refused it, `inconclusive`
(`result: timedOut`) when it did not answer in the time limit or the pipe's own
wait for a free instance timed out. Deeper, the connection attempt reports it.

Each check reports a coverage state
(`passed`, `diagnosed`, `classified`, `inconclusive`, `skipped`,
`notApplicable`), its duration on a monotonic clock, its time limit (`-l`, or sqlcmd's default login
timeout of 8 s; 2 s for SQL Server Browser), and what it found: the addresses
resolved, the operating system's result for every TCP connect (`refused`,
`timedOut`, `hostUnreachable`, ...), the connection's phases (each `passed`,
`failed`, or `abandoned` when the attempt ended elsewhere before it answered;
a phase that ran out of time is the `failedPhase`, and failed), and with `-E` the
Kerberos/SSPI evidence described below. Session validation reports how far the server's clock is from the
client's (`clockOffsetMs`, only beyond the 5 minutes Kerberos tolerates, in
text and JSON alike) and, for a failed query, that the login completed
(`loginCompleted`) and the last operation that succeeded
(`lastSuccessfulOperation`: `login`); for the diagnostic client it reports `retries: 0`: its
`connect_retry_count` is 0, which also turns off its session recovery, so it
never reconnects during the query and the first error is the one reported.
When the session's connection is lost during the query, `transportLoss` says
how, from the I/O error beneath any wrapper: `closed` (a read found the
connection's end), `reset` (WinSock 10054, `ECONNRESET`), `aborted` (10053,
`ECONNABORTED`), `brokenPipe` (`EPIPE`) or `communicationFailure`, with the
operating system's code as `osError`. Nothing observed shows whether SQL
Server, a load balancer, firewall, proxy, NAT, VPN or the client ended it, so
the check is `inconclusive`, the area `undetermined` between
`connectivity.network` and `target.sqlServer`, its finding names no source,
and a limitation says a loss can be intermittent, which one attempt neither
reproduces nor analyzes; only SQL Server's own error is `diagnosed` with
`target.sqlServer`. Through sqlcmd's own driver connection only the driver's
SQLSTATE 08S01 shows a lost connection: it is `communicationFailure`, with no
operating-system code, and no `retries` (the driver's own are not seen); a
driver timeout (`HYT00`, `HYT01`) is `inconclusive` between the network and the
server, and another driver failure without a SQL Server error between the
driver and the server. In text, these show in the details when the query
failed (`login completed; last successful operation: login; retries: 0;
transport loss: reset (OS error 10054)`). When the resolver fails and the client goes on with addresses its
DNS cache kept from an earlier resolution, `nameResolution` reports the
resolver's failure, with `"source": "fallbackCache"` and the cached
addresses (unless a default instance's DAC request then resolved the name, as
described above), and `tcpConnect` is still checked with those addresses.

With `-E`, or an `ActiveDirectoryIntegrated` login that chose Windows
authentication (as described for `-G` above), the connection attempt reports
`spn` with `spnSource`: `requested`,
as the client recorded requesting it at login (after a routing redirect, at
the login where the client was sent); `derived` from the endpoint
when sqlcmd's own driver made the attempt; `diagnosticClient` when the
driver failed and the diagnostic client then logged in for evidence and
requested it; or `serverSpn`, the given `ServerSPN`, which sqlcmd's own driver
is given too, also after the diagnostic client logged in for evidence. The
driver forms its own SPN and reports neither it nor the package it negotiated,
and a limitation says so (it says sqlcmd's own connection forms its own SPN);
with a `ServerSPN`, the limitation says only that sqlcmd's own connection does
not report the package it negotiated.
On Unix, derived SPNs retain the TCP port in `MSSQLSvc@host:port` form;
explicit realm-qualified principals retain their given form.
An explicit `ServerSPN` is displayed verbatim; cache lookup follows the same
platform name-import rules as authentication.
These Kerberos entries (`spn`, `spnSource`, the client's Kerberos credentials
with their records and findings, and the limitations about the SPN, the
credentials and Kerberos encryption types) appear only for endpoints where
Kerberos can apply, and the credentials are not read, nor the SPN looked up,
for others. Where the login's
endpoint is this computer over shared memory (no protocol prefix and a local
name, or the driver reporting shared memory), or, on Windows only, the
loopback over TCP (`localhost`, `.`, `(local)` or a loopback address; after a
routing redirect, the host the last redirect named), the login ends on NTLM
(Windows' Negotiate asks for the SPN first and falls back to NTLM, without an
SPN, for a connection to this computer), so none of them is shown. When
diagnose's own login to such an endpoint reports its security context, that
decides: one that recorded its SPN, negotiated Kerberos, and did not end on NTLM or
retry without the SPN, keeps the SPN, the credentials and the limitations;
without such a login (only sqlcmd's own connection ran) the endpoint decides,
as observed (shared memory and loopback TCP both ended on NTLM). The clock
limitation is not shown for such an endpoint, as a clock difference matters only to
Kerberos. Off Windows (Linux, macOS) a loopback login still uses
Kerberos: GSSAPI forms an SPN for it, so the evidence stays. This computer's
own name over TCP is an ordinary host: it keeps them. The transport is the one
the driver reported or, when it reported none, the one the client's
preliminary attempt ended on, or else where the client goes first. SQL login,
access token and Microsoft Entra reports are unchanged.
For the diagnostic client's own attempt it reports `securityPackage`, the
package asked for (`Negotiate` on Windows, `Kerberos` elsewhere), also when its
security context could not be made, and, once the
security context reports them, `negotiatedPackage` (Negotiate's choice of
`Kerberos` or `NTLM`), `negotiationComplete`, and `retriedWithoutSpn` when it
retried a connection to this computer without an SPN. Negotiate choosing NTLM
is a confirmed finding once the negotiation completed, with a limitation that
Windows does not say why unless that retry explains it; until it completed,
`negotiatedPackage` is only the package being tried (in text,
`negotiated NTLM (incomplete)`), and no finding says Negotiate chose it.
After the attempt, diagnose reads the client's own Kerberos credentials, where
its Kerberos library or Windows keeps them, without asking a KDC for anything
or reading a key: `kerberosCredentialsSource` says where (`KRB5CCNAME`,
`defaultCache`, or Windows' `logonSession`). On Linux, MIT krb5's own
library (`libkrb5.so.3`, loaded at run time) gives the cache's
`kerberosCacheType` (`FILE`, `DIR`, `KCM`, `KEYRING`...), its file
(`kerberosCache`, a label; of a default cache that does not open, as its
configured name shows them) and its tickets. That cache is the default one, the
primary cache of a `DIR`, `KCM` or `KEYRING` collection; when the collection
holds other caches, which the Kerberos library can choose for the server
instead, or its other caches could not all be listed (their code follows the
attempt's errors in the error chain), a limitation says so. Only the tickets of
the cache's own principal count, and whether one has ended is by the library's
clock: this computer's, moved by the KDC's offset from it that a `FILE` cache
can hold in its own header (another cache's in the collection does not move
it). A ticket has ended once its end time has passed, as the library judges it
when it presents a ticket, without the clock skew a server allows. A thread
keyring (`KEYRING:thread:`) is not read: only the thread that holds it can read
it, and the credentials are read on a thread of their own; a limitation says
so. On macOS, whose library is another
implementation, the cache is not read, and a limitation says so: GSSAPI, the
interface the two share, finds the default credentials only by acquiring them,
which can get tickets with a keytab. On Windows,
the LSA gives the logon session's `logonType`, `logonPackage` and
`logonAccount` (a label) and lists its tickets as `klist` does, without a
privilege. They are read, on a thread of their own, as the identity of the
thread the diagnosis runs on, as the login's own were: the client it
impersonates, else the process; a thread that cannot take that identity on
leaves them `unreadable` (`"source": "kerberos"`, with the system error),
never read as the process. `ticketGrantingTicket` is
`valid`, `expired`, `notYetValid` (a
postdated ticket not validated yet, flagged invalid), `absent`, `unreadable`
(its read's own code follows the attempt's errors in the error chain: the
Kerberos library's own words, a system error it passed on labeled as the
operating system's, or, from the LSA, what Windows did not return, with its
`NTSTATUS` as the code), `unavailable` (no Kerberos library) or `notChecked`
(no time left, macOS, or a thread keyring),
with `kerberosPrincipal` (a label), `tgtEndTime` and the ticket's encryption
types; `serviceTicket` is `found` or `notFound` for the SPN, in its realm when
it names one, with its encryption types and key version
(`serviceTicketKeyVersion`, off Windows). The text report says these states
and the logon type in plain words (`not yet valid`, `new credentials`); the
JSON report keeps the values. The ticket-granting ticket shown is
the client's own realm's when one is cached, else another realm's; a usable
ticket is shown before one that has ended or is flagged invalid. Names compare
as the platform's Kerberos library compares them when it finds the tickets a
login presents: on Windows ignoring case; on Linux exactly, a host-based SPN's
host in lower case, as the library puts it in the principal.
They are read for the SPN shown: sqlcmd's own driver check shows one read, the
diagnostic client's evidence login's when that login requested the SPN the
check shows (after a routing redirect, say, another than the check's own read
was for), else the check's own, each with its own records and limitations.
A read, and the SPN made for the endpoint before it, have what is left of the
time limit of the attempt they follow, not a fresh one: what diagnose's own
login left, or, for sqlcmd's own driver, what its connect left (its query is
session validation's), or the evidence login's once that ran; the time they
take is the check's.
`kerberosTicketCache`
keeps its meaning: `found`, `notFound`, `unverified` when the cache could not
be read, `notChecked`, and `notApplicable` on Windows. When the client's own
security package failed at the login without a code that explains it, and the
cache held no valid ticket-granting ticket and no valid service ticket for the
SPN, the login had no Kerberos credentials to present: a confirmed finding. It
is not drawn when the login may have used other credentials: a valid ticket for
a host-based SPN's service on another host name, with the same port or instance
suffix when one was requested and no extra component, which the Kerberos library can
canonicalize the SPN's host name to, a valid ticket for SQL Server's service
(`MSSQLSvc/...`, any host or port) when the SPN the
login requested is not known, a valid ticket-granting ticket for another
realm, which a login to a server in that realm can use (a limitation says
each), or another cache in the collection, or one not listed. A code
says more, and a server that
answered the login was presented credentials, so neither gets it. sqlcmd's own
driver runs in the same process with the same credentials: its failed login
gets the finding when the server answered none of it and the diagnostic
client's evidence login failed at its own login. The driver forms its own SPN,
which it does not report (on Linux `MSSQLSvc/host:port`), unless it is given
one (`ServerSPN`): any valid ticket for SQL Server's service cached may then be
the one it presented, so none may be; a ticket for another service may not.
Windows gets tickets when it needs them, so a logon session without one is
evidence only. A service ticket encrypted with DES, triple DES or RC4, or whose
session key uses one of them, is an informational finding that says which. The
encryption types are those of the tickets found, not every type the account
allows, and a limitation says so.
A security package's failure keeps its codes in the error chain, outer first:
SSPI's `SECURITY_STATUS` (`"source": "sspi"`), or GSSAPI's major status
(`gssapi`) and the Kerberos library's code beneath it (`kerberos`), each with
its symbolic name as `code` and its value as `nativeError` (in hex in text).
The codes decide the check: a KDC with no single account for the SPN (missing,
duplicate or another SPN, which the code does not tell apart), SSPI's target
unknown or unreachable, clock skew, no common encryption type, credentials that
are missing, expired, unreadable or of a type the client's configuration does
not allow, an unreachable KDC or one the client's Kerberos library could not
find for the realm (`KRB5_REALM_UNKNOWN`, which does not establish that the
configuration names no realm; both area `undetermined` between Kerberos and
the network), or a configuration that names no default realm
(`KRB5_CONFIG_NODEFREALM`) are `diagnosed`; a key mismatch, whose causes
the client cannot tell apart, an integrity check that failed
(`KRB5KRB_AP_ERR_BAD_INTEGRITY`, which a KDC reports for a referral ticket it
cannot decrypt with the secret two trusting domains share, so it is not read
as SQL Server's key), a service key that was not available
(`KRB5KRB_AP_ERR_NOKEY`, which does not establish a key mismatch), the client's
own Kerberos library lacking
support for an encryption type (`KRB5_PROG_ETYPE_NOSUPP`: not the KDC's
answer, so it does not establish that no type is shared), Kerberos mutual
authentication failing (`KRB5KRB_AP_ERR_MUT_FAIL`, which does not establish a
key mismatch), SSPI's `SEC_E_WRONG_PRINCIPAL` (the principal
that answered is not the one targeted, which Kerberos reports for a key that
did not match and NTLM can report too; area Windows authentication), SSPI's
`SEC_E_NO_AUTHENTICATING_AUTHORITY` (a
domain controller not reached, a wrong domain name or a failed trust, which the
status does not tell apart; area `undetermined` between Windows authentication
and the network), and a failure without a specific code are
`inconclusive`. SQL Server's 18452 is reported with a limitation that it alone
does not establish one cause.
When the login failed in a way the SPN's registration can explain (a code that
points at the SPN, such as a principal the KDC has no single account for, a
target unknown, a key mismatch, a service key that was not available, SSPI's
wrong principal or no common encryption type, or no specific
code), SQL Server answered 18452, or Negotiate chose NTLM, diagnose looks the
SPN up in the directory: one read-only search for exactly that SPN, with the
user's own credentials (on Windows, those of the client the thread running
the diagnosis impersonates, as the login's own were; a thread that cannot take
that identity on fails the lookup), within what is left of the attempt's time
limit, and
never for this computer's own name. A host-based SPN (`MSSQLSvc@host:port`, as
diagnose makes it off Windows) is searched as the directory holds it
(`MSSQLSvc/host:port`, shown as `spnSearched`), port included, as ODBC Driver
18 requests it over TCP; a `ServerSPN` is searched as given.
On Windows, Windows LDAP (`wldap32.dll`, loaded at run time) binds to a
global catalog of the client's forest: the forest of the client's realm (its
Kerberos principal's, which a logon session gives whatever its ticket's
state, or, with no ticket, its account's domain), as Windows' domain
controller locator names it, waited for until the time limit on a thread of
its own that does not take on the client's identity, else this computer's
domain's forest. A network-only logon session (`runas /netonly`) with no
ticket yet is not searched (`realmUnknown`): Windows reports the account that
started it, not the one its credentials are, so its realm is not known. The
session is signed and sealed, or not bound at all, and
each of the bind's round trips waits no longer than what is left of the time
limit (Windows LDAP's default is two minutes). Elsewhere, a
global catalog of the client's realm (on macOS, whose cache is not read, the
realm of the default credentials GSSAPI finds for the bind), else one of its
domain controllers, is
found through Active Directory's DNS records (`_gc._tcp`, then, only when no
global catalog takes the connection, `_ldap._tcp.dc._msdcs`), which no other
directory has, each connection with a share of the time left among the
servers still to try, and bound to with the
user's Kerberos ticket (SASL GSSAPI with the Kerberos V5 mechanism), which
needs a valid ticket-granting ticket. A domain controller of a realm that is
a child domain, which has no global catalog records of its own, names its
forest's root domain (its RootDSE's `rootDomainNamingContext`): a global
catalog of the forest is searched then, within half of the time left (reading
the RootDSE and finding the catalogs included), and the domain's own search
keeps the other half, else the domain. The bind must
authenticate the server, with integrity and sequencing, and agree a sealed
layer (when the Kerberos context provides confidentiality), else a signed
one, before its answer is used: a server that ends the bind sooner, or offers
neither, is a failed lookup, and so is a message on a sealed layer that was
not sealed. `spnLookup` is `found`, `notFound` or
`multiple` within `spnLookupScope` (`forest` or `domain`): no account, or more
than one, is a confirmed finding, and one account is shown (`spnAccounts`, a
label) with its `spnAccountType` and, from a domain controller, the
`spnAccountEncryptionTypes` it allows (`notSet` for none); a global catalog
does not hold them, and a limitation says so. The search binds as the user,
so it finds only accounts the user may read: with no account found, a
limitation says that one the directory's permissions hide is not found,
though the KDC still finds it. `noDirectory`, `noCredentials`,
`realmUnknown`, `refused`, `failed` and `notChecked` (no time left) claim
nothing about the
SPN: a limitation says so, and a directory's own error follows the attempt's
in the error chain (`"source": "ldap"`, with the system error of a directory
not reached), never worded as the login's own connection failing. The search
does not reach a trusted
forest and, through a domain controller, only that domain. sqlcmd's own driver
requests the same SPN: its check gets the lookup when the server refused its
login with 18452 or the diagnostic client's evidence login failed that way or
chose NTLM. The lookup, and the credentials read before it, have what is left
of the time limit of the driver's attempt, or of the evidence login once that
ran, and the time they take is the check's.
Session validation of such a login reads `authScheme`, the scheme SQL
Server authenticated the login with (`CONNECTIONPROPERTY('auth_scheme')`:
`KERBEROS`, `NTLM`), in the same query, so it costs no round trip; NTLM is a
confirmed finding unless the client already reported that Negotiate chose it.
sqlcmd's own driver connection runs native's fixed three-column query, so it
reports no scheme. Session validation compares SQL Server's clock with this
computer's, also when it reports no offset: a limitation says it is not the
KDC's time (not shown for a local endpoint, as above, where Kerberos does not
apply). The report adds:

- `executionStatus` (`completed`, `partial`, `canceled`, `failed`,
  `invalidInvocation`) and `diagnosticOutcome` (`passed`, `issueDetected`,
  `inconclusive`, `notEvaluated`), and an exit code per category: 0 passed,
  1 issue detected, 2 inconclusive, 3 partial, 4 canceled, 5 internal failure,
  6 invalid invocation. A run is `partial` when this computer would not let a
  check run (for example, the operating system refused to open the socket), or
  when diagnose could not complete a check (`notSupported`, such as a Microsoft
  Entra password login, whose token diagnose does not acquire), and
  `canceled` when the host cancels it (`mssql_sqlcmd_diagnostics_cancel`; sqlcmd
  does so on Ctrl+C): the checks that finished are kept and the others are
  skipped as `canceled`;
- findings marked `confirmed`, `suspected` or `informational`, and no
  remediation advice beyond the request for a named instance's port above;
- the ordered error chain, with SQL Server's errors in the order the ODBC
  driver lists them: an error with its own SQLSTATE (18456 is 28000) before
  one given its class's (42000 for classes 11 to 18, then HY000, then 01000),
  otherwise as received, not by class. In text, an error the driver has a
  wording for is printed as sqlcmd prints it
  (`Sqlcmd: Error: sqlcmd diagnose : ...` for an error of diagnose's own
  checks), once when several addresses give the
  same line, ending in one period; any other error is printed with its
  identifiers (SQL Server error, state and class, operating-system error,
  symbolic code). The JSON report keeps every error with its identifiers, the
  line sqlcmd printed for it as `printedText` (when sqlcmd printed one and it
  differs from `text`), and `fromMessageText` where a
  classification relied on message text. After a failed connection the chain
  ends with the driver's summaries, as `client` errors:
  `networkRelatedError` when the transport did not open,
  `preloginFailure` or `communicationLinkFailure` when a pre-login or login
  read failed after it opened, or `clientUnableToEstablishConnection` after a
  failed TLS handshake (with the driver's link to its encryption guide only
  for `-N` mandatory without `-C`, as the driver decides it, whatever the TLS
  error), and `loginTimeoutExpired` only when a time limit ran out
  (outside Windows it comes before the errors it sums up, where the driver
  prints it). When the client's own time limit runs out, its error has the
  code `timedOut`; when the server closed the connection, `connectionClosed`
  (a read that failed, summarized as such in pre-login and login);
- the specialist domain for a support handoff (`connectivity.network`,
  `security.tlsCertificate`, `security.authentication.sql`, ..., or
  `undetermined` with candidates; the text report names them in words, such as
  `not determined (could be: driver, network, SQL Server)`), never presented as a root cause; unless a
  diagnosed check named it, the text and `specialistDomain.note` say it is the
  area for a support handoff, not a confirmed cause;
- limitations, such as the connection client used;
- the client's operating system and version;
- `tracingGuide`, a stable link to the driver-tracing documentation, when the
  connection attempt or session validation ends where the client's evidence
  does not reach.

The diagnostic coverage matrix the checks follow is
[documented separately](diagnose-coverage.md).

## JSON output

`--format json` writes one document with the header the query output of
`--format json` has (see [JSON output](json-output.md)), then what is specific
to diagnose, and everything the run produced in one `output` array, grouped by
kind. The
`sqlcmd` and `connection` objects are the same definition in both documents,
and `contractVersion` stays `1.0` (the feature is unreleased, so the shape
could change without a migration):

```json
{
  "contractVersion": "1.0",
  "command": "diagnose",
  "sqlcmd": { "version": "18.7.0002.1", "platform": "win-x64" },
  "connection": { "server": "tcp:db01,1433", "database": "database-1", "authentication": "SqlPassword",
                  "user": "user-1", "encryptMode": "mandatory", "trustServerCertificate": false,
                  "authenticationOutcome": "failed" },
  "startTime": "2026-12-23T06:41:13.669Z",
  "durationMs": 170,
  "executionStatus": "completed",
  "diagnosticOutcome": "issueDetected",
  "exitCode": 1,
  "exitCategory": { "name": "issueDetected", "meaning": "the diagnosis identified an issue" },
  "specialistDomain": { "primary": "security.authentication.sql", "candidates": [] },
  "sharingWarning": "Diagnostic output may contain unobfuscated server names, ...",
  "reviewBeforeSharing": [ "Review error messages before sharing: ..." ],
  "requestedDepth": "sessionValidation",
  "requestedDepthIsDefault": true,
  "client": { "os": "windows", "osVersion": "Windows 10.0.26300" },
  "localDetail": false,
  "deepestPhaseEvaluated": "connectionAttempt",
  "output": [
    { "type": "check", "check": "connectionInput", "depth": "connectionInput", "status": "passed", ... },
    { "type": "check", "check": "connectionAttempt", "depth": "connectionAttempt", "status": "diagnosed", ... },
    { "type": "error", "source": "driver", "check": "connectionAttempt", "number": 18456, "nativeError": 18456,
      "sqlState": "28000", "category": "authentication", "text": "Login failed for user 'user-1'.", ... },
    { "type": "finding", "certainty": "confirmed", "check": "connectionAttempt", "text": "..." },
    { "type": "limitation", "text": "..." }
  ]
}
```

- **Header.** `contractVersion`, then `command` (`diagnose`, the document's
  identifier), then `sqlcmd`, `connection`, `startTime`, `durationMs`,
  `executionStatus`, `diagnosticOutcome` and `exitCode`, which are the query
  output's fields, in its order (it has `operationOutcome` where diagnose has
  `diagnosticOutcome`). After them come diagnose's own: `exitCategory` and
  `specialistDomain` (the run's classification, `primary`, `candidates` and
  `note`, beside the outcome), `sharingWarning` and `reviewBeforeSharing` (top
  level, never in `output`), `requestedDepth`, `requestedDepthIsDefault`,
  `client`, `localDetail`, `deepestPhaseEvaluated` and `tracingGuide`, then
  `output`.
- **`connection`** is the query output's object: `server`, `database` and
  `authentication` (`server` and `authentication` are `null` when unknown;
  `database`, the one in use once connected, otherwise the one asked for, as a
  label unless `--local-detail`, is left out when there is none), `user` (the
  login name of a SQL login, a label unless `--local-detail`; the query output
  has the name itself), `encrypt` (whether the session was encrypted; left out
  when no session was established or the driver did not say), `encryptMode`
  (what was asked for), `trustServerCertificate` (what was asked for; `false`
  with strict encryption, which validates the certificate whatever `-C` asked), and, only when a session was
  established, `serverVersion` (as the session validation's connection reports
  it), `connectMs` (the time the connect itself took, not the connection
  attempt check's `durationMs`, which also holds the diagnostics that follow
  it) and `targetType`, when known. A login that SQL Server accepted but whose
  database could not be opened opened no session: its `authenticationOutcome`
  is `succeeded` and none of these appear.
  Diagnose adds `serverName` (the name the server reported for itself, when it
  did; `server` is what `-S` named), `authenticationOutcome` (`succeeded`,
  `failed` or
  `notEvaluated`: what became of the login) and the connection options of the
  request, each left out at its default (`hostNameInCertificate`,
  `applicationIntent`, `multiSubnetFailover`, `packetSize`,
  `dedicatedAdminConnection`, `workstationName`, `serverSpn`, `attachDbFile`,
  `serverCertificate`, `failoverPartner`, `ipAddressPreference` and
  `transparentNetworkIpResolution`). There is no separate `server` object.
- **`output`** lists what the run produced, grouped by kind, each element typed
  (the type names are English in every locale): first every `check` in the
  order it ran (one timeline of phases: its `check`, `depth` and `status`, why
  it was skipped, its fields, `sources`, `attempts` and `phases`); then every
  `error` in the order it occurred (`source`, `check`, `number`,
  `nativeError`, `state`, `class`, `osError`, `code`, `sqlState`, a `category`,
  the error's words as `text`, always present, trimmed and named as in the
  query output's `error` elements, and `printedText`, the line sqlcmd printed
  for the event (`Sqlcmd: Error: ...`, as the text report shows it), only when
  sqlcmd printed one and it differs from `text`;
  `superseded`), each linked to its check by its `check` field, not by
  position (an error before any check ran, such as one about the command line,
  has no `check`); then the `finding`s, which are
  conclusions rather than events (`certainty`, `check`, `text`); then the
  run's `limitation`s (`text`); and last each out-of-scope `observation` (`id`,
  `status: outOfScope`, `check`, `text`, `evidence`, `specialistDomain`,
  `handoff`: it never changes the outcome, execution status or exit category).
  A failing run is, for example, six `check`s, three `error`s and a `finding`.
  An invalid request (exit code 6) is one `error` with `code`
  `invalidInvocation`: its `text` is the message, and `printedText` the line
  sqlcmd printed (`Sqlcmd: Error: diagnose : ...`).
  The old top-level `checks`, `errors`, `findings`, `limitations` and
  `outOfScopeObservations` lists, and `target`, `login` and `server`, are gone.
- **`category`** classifies an `error` as the query output does, where it can
  be told: `authentication` (SQL Server's 18456 and its kin, SQLSTATE `28xxx`,
  a failed Microsoft Entra token, or a refusal by a security library:
  SSPI, GSSAPI, Kerberos), `timeout` (SQLSTATE `HYT00`, or a time limit the
  client's check ran out of, including addresses not tried because the time
  limit was spent on earlier ones, but not those left after a local failure),
  `cancellation`, `connection` (name resolution,
  the Browser, TCP, TLS, the pre-login and login of the connection attempt, and
  a connection the server closed, in any check)
  or `query` (session validation's query). It is derived as the
  [query output's](json-output.md#sqlcmd-json-output) is: from the error's
  identifiers first, then from the check it arose in; an error of sqlcmd's own
  about the input has none, nor has an informational record (class 10 or lower,
  such as a login's `Changed database context`, or a SQLSTATE `01xxx` warning,
  except `01000` without a SQL Server error number: the driver manager's own,
  such as unixODBC's `Can't open lib`, which is a `connection` error), nor what
  diagnose reads for itself (`lsa` and `ldap` records). A security library's
  failure (`sspi`, `gssapi`, `kerberos`) is an `authentication` error only when
  the login failed. The whole chain decides over a record seen alone:
  when SQL Server accepted the login but could not open the database (4060,
  4064), the 18456 that comes with it is a `connection` error, not an
  `authentication` one, and keeps its number and SQLSTATE; the query output
  decides the same, whichever of the two errors comes first.

Both reports follow sqlcmd's locale (see [localization](localization.md)). In
JSON only sqlcmd's own prose is translated: `sharingWarning`,
`exitCategory.meaning`, a check's `detail`, a finding's `text`, a limitation's
`text`, `reviewBeforeSharing`,
`specialistDomain.note`, `client.osVersion`'s wording and sqlcmd's own
`text` of an `error` (which includes the plain wording of diagnose's own TLS,
client and security errors). Keys, ids, names, codes, statuses, exit codes,
element `type`s and
`contractVersion` are the same in every locale, as are texts sqlcmd does not
own: SQL Server's and the operating system's messages as received, and the
driver's wording in an error's `printedText`.

FR-097 observations are separate from required checks. After an observed
session transport loss, an `observation` element identifies recurrence/source
analysis as `outOfScope`, retains the check's evidence, names network and SQL
Server specialists, and gives a tracing handoff. The text report has the same
separate section. One loss does not prove intermittency or its cause.
The required `sessionValidation` check remains in scope and keeps its result;
observations never change aggregation, execution status or exit category.
No `observation` element is emitted when nothing was observed.

## Sharing and privacy

Diagnose output is for review before sharing; it is never share-safe. Every
report begins with this warning, in the report's locale
(`diagnose.sharing.warning`; in JSON, the top-level `sharingWarning`); in
English:
"Diagnostic output may contain unobfuscated server names, host names, and IP
addresses. Review the output before sharing it." Server, instance and host
names (the `-F` certificate name included), IP addresses, named pipe paths and
Kerberos SPNs identify the endpoint and are shown as they are. Database and
user names, Kerberos principals and logon accounts, and file paths (a Kerberos
credentials cache's) are replaced with labels (`database-1`, `user-1`,
`path-1`) that are stable within one run only, in the text and JSON report
alike, and in error text where they appear as whole words. The user names
include the one given with `-U`, the login a SQL Server login failure names
(`Login failed for user 'DOMAIN\user'`, found by the error number or SQLSTATE,
whatever the server's language, and by the English wording) and, when a message
quotes it, the account of the person running sqlcmd (`DOMAIN\user`,
`user@DOMAIN` and the user principal name on Windows, the account name
elsewhere). Three things are shown as they are. `NT AUTHORITY\…` principals,
`(null)` and `<token-identified principal>` name no one's account and are often
the clue to the failure. Off Windows, the account name is replaced only where it
stands as a name (in quotes, or next to `\` or `@`), so a path such as
`/home/alice/…` shows it. And the user principal name is asked of Windows only
when a message has an `@`, within 2 s (or the `-l` limit, if shorter): if it is
not returned in time, a message that quotes it shows it. Names in findings and limitations are replaced the same way (a directory given
with a trailing separator, such as `DIR:/home/alice/cache/`, also where a file
name in it follows: `path-1/primary`; not one made only
of punctuation that could be the text's own, such as the database `.` or the
cache `FILE:.`; a file such as `/---` is replaced). `--local-detail`
shows them as they are (JSON `localDetail: true`); the text report's line
about how they are shown is printed only when the run has a database or user
name (a Kerberos principal or logon account is one). Text sqlcmd cannot
classify, such as error messages, is flagged for review before sharing (the
text report's note, on its own line after the list, and
`reviewBeforeSharing` in JSON: the JSON keeps every error, a superseded one or
a driver record sqlcmd does not print too, and shows its text, so it has the
errors note whenever it holds any error (it covers the findings too), and
otherwise the findings note when a finding quotes a message; the text report
prints the errors note only when it prints an error, and otherwise the
findings note when a finding quotes a message),
with or without local detail.
Certificate subject and SAN names and connection-option file paths
(`AttachDBFileName`, `ServerCertificate`) are labelled the same way
(`certificate-1`, `file-1`). The password is never part of the report, and
neither is a Kerberos key or ticket.

For transport evidence, `mssql-tds` makes one diagnostic connection attempt,
through its diagnostic entry point (`TdsConnectionProvider::diagnose_client`):
it resolves the name, asks SQL Server Browser (past its instance cache)
whenever the attempt reaches it, follows its protocol order, connects, and
logs in. The depth sets
where it stops: after resolution (`endpointResolution`), or once the
transport is open, before pre-login (`networkReachability`). Over TCP, once an
address accepts, the client also connects to the addresses after it (up to
64), at the same time and each within the time limit, closing each
connection at once, so every address is reported while the login goes on
over the first. The
attempt's connect-stage spans (target `mssql_tds::connect`, see
`mssql_tds::connection::connect_stage`), recorded by a `tracing` layer that
enables nothing else, are the evidence: each stage (`dns`, `instance_lookup`,
`tcp`, `pipe`, `prelogin`, `tls`, `login`) records what it found, and whether
it succeeded or failed with what; a stage the time limit cut short was
abandoned, which is not a failure.

Strict (TDS 8.0) transport diagnostics include TLS negotiation. On macOS,
Network.framework combines TCP connection and TLS negotiation in one attempt.
If that attempt times out, `tcpConnect` is inconclusive, with
`"tcpAcceptance": "unknown"`: the report does not claim that no server accepted
TCP, because the peer may have stalled during TLS, and its errors end with
`loginTimeoutExpired` but not the network-related summary for a transport that
did not open.
Successful attempts and explicit TCP refusals retain their usual results.

A server given without a protocol prefix or port on Windows follows the
client's protocol order: shared memory first for this computer (when it
connects, the TCP checks do not apply), then TCP, then named pipes. The
errors of a transport the order moved past stay in the JSON report, marked
`superseded`, as a normal run would not print them. When TCP does not
connect and the named pipe the order then tries opens, the TCP checks that
failed do not apply either (`notApplicable`: sqlcmd's connection did not use
TCP), and neither the outcome, the execution status nor the specialist area
counts them. An informational finding names the pipe the order moved on to
after TCP: for a named instance the one SQL Server Browser listed (as
`pipeSource: sqlBrowser` says), otherwise the server's standard pipe. With a port, or
elsewhere, it is TCP alone, and `lpc:` (on Windows, to this computer only)
or `np:` diagnoses a transport directly. At `endpointResolution`, which opens
no connection, a local named instance given this way is not looked up, as
the client asks SQL Server Browser only once shared memory has failed:
`instanceResolution` is `inconclusive`, with `"result": "notLookedUp"`, and
the outcome is `inconclusive`. Run the default depth, or give
`tcp:host\instance` to check the Browser lookup.

When the caller passes its own driver connection (`driver_connect`: native
sqlcmd connects with its ODBC driver and every connection option, as for a
query), that connection makes the connection attempt and session validation
and decides the result, even if a preliminary name or TCP check failed.
`mssql-tds` still makes its diagnostic connection for
the name, instance and transport checks, stopping once the transport is open,
without logging in; it logs in, as a normal run does, only when the driver
failed and its errors leave the cause open, and its findings are then
evidence. After a refused login or database it does not log in, so a wrong
password is never tried twice; the one exception is an
`ActiveDirectoryIntegrated` login whose choice between Microsoft Entra and
Windows authentication the driver did not show, as described for `-G` above,
which sends no password. The driver's records are the chain's `driver`
errors: in text, those
sqlcmd prints appear as sqlcmd printed them (`Sqlcmd: Error: <ODBC driver
name> : ...`); the JSON report keeps every one, with its `sqlState`. They
include the driver's own summaries, so diagnose adds none.
Connection records are kept separate from query records: a login information
message such as 5701 cannot replace a failed query's actual error. The deciding
session query is the same edition/clock probe for ODBC and `mssql-tds`;
`mssql-tds` adds `authScheme` to it for an integrated login.
Native sqlcmd runs only that minimal query; it does not issue another query
for version, transport, server name or database metadata. Those details are
unavailable unless the caller already knows and supplies them. A successful
native connection supersedes preliminary diagnostic-client failures even when
its transport is unavailable; the report does not infer a transport from that
success.
The `Client:` line also names sqlcmd's version. The report's limitations say
when the evidence comes from the diagnostic client rather than the ODBC driver.
The callback applies its supplied login time limit and
sets the minimal query's ODBC statement timeout. Minimal-probe result-shape
and column-read failures fail session validation rather than becoming SQL
NULL values. On Ctrl+C, native sqlcmd stops waiting for a pending ODBC
connection without waiting for its login timeout. The connection worker owns
its input and handles until it can clean them up and does not access the
returned report. For setup statements and the minimal probe, sqlcmd requests
ODBC statement cancellation outside the signal handler and waits for the
operation to finish before freeing its handles or callback state. A driver
that does not honor statement cancellation may still wait for its configured
timeout. Checks that have finished are retained; checks not started are marked
canceled.
When a diagnostic evidence
login was necessary, `connectionAttempt.diagnosticClient` says whether it
connected or failed; it never replaces the authoritative ODBC result. No JSON
key and no line of the text report carries the driver's product name (the
driver's own messages, quoted as they are, can). In the text report, the
Connection attempt row shows that evidence login's phases as an ordinary row
does, whatever its outcome ("pre-login 4 ms, TLS 14 ms; certificate valid
until ..." when it connected, without the login time; "pre-login 1 ms, TLS 5 ms
FAILED; TLS failure: untrusted certificate chain" when it failed), with no
"diagnose's own check" wrapper and nothing when it has no phases; whenever the
row shows details of diagnose's own attempt, the Limitations say once that the
evidence comes from diagnose's own connection. The JSON check keeps every
phase, the login's included. The errors of diagnose's own attempts after
sqlcmd's own connection failed, the evidence login and the handshake that stops
before the login alike, are not recorded: the JSON's `error` elements list what the text
report prints (the driver's records and the preliminary checks' own), and what
those attempts found stays in the findings (a failed handshake's reason, with
its symbolic status), the check's fields and phases (`tlsFailure`,
`failedPhase`, `diagnosticClient`), the classification and the limitations.
No finding compares the two connections beyond the cases where the server
refuses sqlcmd's connection but accepts diagnose's.

`mssql-tds` is 64-bit only, so 32-bit builds (`win-x86`) leave diagnose out:
there `mssql_sqlcmd_diagnostics_run` returns `MSSQL_SQLCMD_UNSUPPORTED`.
`mssql-tds` is compiled into the archive and needs the TLS libraries it uses.
On Windows these are Schannel and other Win32 libraries, listed in
`native-static-libs.txt`. On Linux the archive does not link OpenSSL: it loads
`libssl.so.4`, else `libssl.so.3`, else `libssl.so.1.1`, when TLS is first used,
so `native-static-libs.txt` lists no `libssl` or `libcrypto`; without OpenSSL
installed, only TLS connections are unavailable.
