# ODBC Connection String Parser

`mssql-odbc/src/connection/connection_string_parser.rs` parses the connection
string handed to `SQLDriverConnect` / `SQLBrowseConnect`. It is a single-pass,
character-by-character **state machine** that reproduces the behavior of the
shipping msodbcsql driver's `ParseAttrStr`
(`Sql/Ntdbms/sqlncli/odbc/sqlcconn.cpp`). The goal is byte-for-byte parity with
the C++ driver, **including its quirks**, so that applications migrating from
`msodbcsql18` see identical parsing semantics.

## Why a state machine (and not token splitting)

The previous implementation used a two-phase design: a `tokenize` pass that split
the string on `;`, trimmed each key/value, and stored them in a `Vec`, followed by
an interpretation pass. That approach is *convenient* but does **not** match ODBC.
The msodbcsql parser walks the string one character at a time and makes decisions
inline, which produces observably different results in several cases:

| # | Input | Old tokenizer | msodbcsql `ParseAttrStr` (now) |
|---|-------|---------------|--------------------------------|
| 1 | `Server=h;bogus;UID=u` | `bogus` skipped, `UID=u` set | key becomes `bogus;UID` (scan reads through `;`); unknown → ignored; **UID never set** |
| 2 | token with no `=` | skip token, **continue** | `S_FALSE`, **stop parsing** |
| 3 | `Server =h` (space before `=`) | trimmed → matches `Server` | key = `"Server "` → **no match**, ignored |
| 4 | `Key= v ` (spaces in value) | trimmed to `v` | value = `" v "` verbatim |
| 5 | `PWD={a}}b}` | value `a`, rest skipped | value `a}b` (`}}` escape) |
| 6 | `PWD={val}junk;X=y` | `val`, skip to `;`, continue | `S_FALSE`, **stop** (junk after `}`) |
| 7 | unterminated `{` | warn, keep partial, continue | `S_FALSE`, stop |
| 8 | recognized-but-unsupported key (e.g. `QuotedId`) | warns / small allow-list | recognized → **no warning** |

These are semantic differences, not cosmetic ones, so the tokenizer could not be
patched into fidelity — it had to be replaced by the single-pass scanner.

## The algorithm

For each key/value pair, repeated until end of input:

0. **Clean-exit guard.** *Before* skipping anything, if the cursor is already at
   end-of-input, stop with **no warning** (msodbcsql `ParseAttrStr`'s outer-loop
   condition `cchAttrStr && *lpsz`). This point is reached only when the previous
   iteration left the cursor exactly at the end — a value that ran to the end, or
   the single trailing `;` consumed in step 9. This is what makes one trailing
   separator clean while a run of two or more warns (see step 3).
1. **Skip leading** runs of ODBC whitespace **and** the separator `;`.
   ODBC whitespace (`ISSPACE`) is exactly `space \f \n \r \t \v` — deliberately
   narrower than Rust's `char::is_whitespace` (e.g. a non-breaking space is *not*
   skipped).
2. **Read the key** up to `=`. The scan **reads through `;`** — it stops only on
   `=` or end-of-input. A token lacking its own `=` therefore merges with the text
   that follows it.
3. **No `=` in the remainder** → set the warning flag and **stop parsing**
   entirely (everything parsed so far is kept). This is msodbcsql `S_FALSE` +
   `goto RetExit`. This also fires for the *empty* key produced when step 1 skips a
   **trailing run of 2+ separators** (or a trailing `;` followed by whitespace): the
   run is consumed, the cursor lands on end-of-input, and the empty key has no `=`.
   So `Server=h;UID=u;` is clean, but `Server=h;UID=u;;` and `Server=h;UID=u; `
   warn — matching msodbcsql byte-for-byte (verified against ODBC Driver 18).
4. **Classify the key** (case-insensitive, **no trimming**):
   - *Mapped* — a key we act on. First occurrence stores the value; duplicates are
     discarded (**first-wins**).
   - *Ignored* — recognized by msodbcsql but not acted on here (e.g. `Driver`,
     `DSN`, `QuotedId`, `OEMToANSI`). No warning.
   - *Unknown* — not in the table. Raises an `01S00` warning, but **parsing
     continues** to the next pair; the value is parsed and discarded. Never fails
     and never halts the scan.
5. **After `=`, if at end-of-input** → warning + **stop** (value never set).
6. **Read the value**:
   - `{`-prefixed → **braced**: ends at a single `}`; `}}` is an escape for a
     literal `}`. An unterminated brace consumes the rest of the string, warns, and
     stops. After the closing `}`, the next character must be `;` or end-of-input;
     anything else warns and stops (the value is still stored first).
   - otherwise → **unbraced**: ends at the next `;` or end-of-input.
   - The value is copied **verbatim** — no trimming.
7. **Validate & store** for mapped keys. An invalid value on a *validated* key is a
   hard error (`E_FAIL` → `Err(InvalidAttrValue)`), returned immediately.

### State diagram

```mermaid
stateDiagram-v2
    [*] --> Loop
    Loop --> Done: at end of input (clean exit, no warning)
    Loop --> SkipLeading: more input
    SkipLeading --> ReadKey: consume run of whitespace and semicolons
    ReadKey --> AfterEquals: equals sign
    ReadKey --> StopWarn: end, no equals (incl. empty key after a trailing separator run)
    AfterEquals --> ReadBraced: open brace
    AfterEquals --> ReadUnbraced: other char
    AfterEquals --> StopWarn: end of input
    ReadBraced --> ReadBraced: doubled brace escape or normal char
    ReadBraced --> AfterBrace: single close brace
    ReadBraced --> StopWarn: end, unterminated
    AfterBrace --> Emit: next is semicolon or end
    AfterBrace --> StopWarn: next is junk
    ReadUnbraced --> Emit: semicolon or end
    Emit --> Loop: consume one separator
    StopWarn --> Done: set has_warnings
    Done --> [*]
```

## Return codes → ODBC diagnostics

| msodbcsql | Meaning | Rust surface | ODBC result |
|-----------|---------|--------------|-------------|
| `S_OK` | clean parse | `Ok((params, false))` | `SQL_SUCCESS` |
| `S_FALSE` | warning condition | `Ok((params, true))` | `01S00` + `SQL_SUCCESS_WITH_INFO` |
| `E_FAIL` | invalid value on a validated key | `Err(InvalidAttrValue)` | connect fails |

`S_FALSE` (the `01S00` warning) is raised by two different classes of condition,
and they behave differently with respect to the rest of the string:

**Warn and continue** — an **unknown / unrecognized keyword**. msodbcsql sets
`hr = S_FALSE` but does *not* `goto RetExit`, so the loop keeps going. Because `hr`
is never reset back to `S_OK`, the warning "sticks" and is returned at the end —
but **every later key/value pair is still parsed and stored.**

**Warn and stop** — a **structural malformation**, each of which does
`goto RetExit` and abandons the rest of the string:

- no `=` in the remainder (key with no separator),
- an empty key at end-of-input left by a **trailing run of 2+ separators** (or a
  trailing `;` followed by whitespace) — a single trailing `;` is clean,
- no value after `=` (end-of-input right after `=`),
- an unterminated `{` brace,
- data after the closing `}` of a braced value.

So a single unknown keyword does **not** halt parsing, whereas any of the five
structural problems halts it immediately. In both cases whatever was parsed before
the stopping point is kept.

Only an invalid **value** on a recognized, validated key is a hard error: msodbcsql
returns `E_FAIL` (→ `Err(InvalidAttrValue)`) and the connect fails. Unknown or
invalid *keywords* never fail.

## Mapped connection attributes

`MAPPED_KEYS` is the single source of truth for the keywords the parser acts on.
Each maps (case-insensitively) to a `ConnectionParams` field, which
`driver_connect` then wires into the mssql-tds `ClientContext` / `EncryptionOptions`.
Several spellings can share one slot, giving first-wins semantics across the whole
synonym group (e.g. `Server` / `Addr` / `Address`). The `Server` group is the one
exception to plain first-wins: a non-empty `Address` / `Addr` takes precedence over
`Server` regardless of position, and an empty `Address` falls back to `Server`,
matching the msodbcsql driver (`sqlcconn.cpp` builds its login target from `KEY_ADDR`
when Address has a value, otherwise `KEY_SERVER`). (This only affects callers that
pass both keys directly; mssql-python collapses the group to a single canonical
`Server` before it reaches the driver.)

| Connection-string key(s) | mssql-tds landing spot | Value handling |
|--------------------------|------------------------|----------------|
| `Server` / `Addr` / `Address` | `create_client(server)` | verbatim (`server,port`); `Address`/`Addr` wins over `Server` |
| `Database` | `ClientContext::database` | verbatim |
| `UID` | `ClientContext::user_name` | verbatim |
| `PWD` | `ClientContext::password` | verbatim, redacted in logs |
| `Authentication` | auth resolution | recognized-keyword set |
| `Trusted_Connection` | integrated auth | `Yes` / `No` |
| `Encrypt` | `EncryptionOptions::mode` | `Yes` / `Mandatory` / `No` / `Optional` / `Strict` |
| `TrustServerCertificate` | `EncryptionOptions::trust_server_certificate` | `Yes` / `No` |
| `LongAsMax` | parameter declaration policy | `Yes` selects MAX types for LONG bindings; other values select legacy types |
| `HostnameInCertificate` | `EncryptionOptions::host_name_in_cert` | verbatim |
| `ServerCertificate` | `EncryptionOptions::server_certificate` (path) | verbatim path |
| `ServerSPN` | `ClientContext::server_spn` | verbatim |
| `AttachDBFileName` | `ClientContext::attach_db_file` | verbatim path up to `_MAX_PATH` UTF-16 code units; an explicit `SQL_COPT_SS_ATTACHDBFILENAME` takes precedence |
| `APP` | `ClientContext::application_name` | verbatim |
| `ApplicationIntent` | `ClientContext::application_intent` | `ReadOnly` / `ReadWrite` |
| `MultiSubnetFailover` | `ClientContext::multi_subnet_failover` | `Yes` / `No`; omission inherits startup policy |
| `TransparentNetworkIPResolution` | compatibility validation only | `Disabled` is a no-op; `Enabled` fails with `HYC00` |
| `Failover_Partner` / `FailoverPartner` | `ClientContext::failover_partner` | suppresses inherited MSF on every platform; no mirroring (parity entry 36) |
| `IpAddressPreference` | `ClientContext::ipaddress_preference` | `IPv4First` / `IPv6First` / `UsePlatformDefault`; unknown → `IPv4First` |
| `ConnectRetryCount` | `ClientContext::connect_retry_count` | integer 0–255 (rejected if out of range) |
| `ConnectRetryInterval` | `ClientContext::connect_retry_interval` | integer 1–60 seconds (rejected if out of range) |
| `KeepAlive` | `ClientContext::keep_alive_in_ms` (×1000) | integer, seconds (saturating) |
| `KeepAliveInterval` | `ClientContext::keep_alive_interval_in_ms` (×1000) | integer, seconds (saturating) |
| `PacketSize` | `ClientContext::packet_size` (u16) | nonzero bytes clamped to 512–32768; `0` preserves the pre-connect attribute seed, or the protocol default if no nonzero seed exists |

This mirrors the canonical keyword set that mssql-python normalizes to before it
hands the string to the driver, so a mssql-python application can target mssql-odbc
without changing its connection strings.

## Value validation

Whole-value, case-insensitive, exact match (not prefix, not `y`/`1`):

- **Yes/No** keys (`TrustServerCertificate`, `Trusted_Connection`,
  `MultiSubnetFailover`): `Yes` | `No`.
- **`Encrypt`**: `Yes` | `Mandatory` | `No` | `Optional` | `Strict`.
- **`ApplicationIntent`**: `ReadOnly` | `ReadWrite`.
- **`TransparentNetworkIPResolution`**: `Enabled` | `Disabled` at parse time.
  Connect rejects `Enabled` with `HYC00`; `Disabled` is a no-op independent of
  MSF. Other spellings are `HY024`, not silently ignored.
- **`IpAddressPreference`**: `IPv4First` | `IPv6First` | `UsePlatformDefault`. Unknown
  values are **not** rejected — they are accepted and fall back to `IPv4First` when
  mapped onto the `ClientContext`, matching msodbcsql.
- **Integer** keys (`ConnectRetryCount`, `ConnectRetryInterval`, `KeepAlive`,
  `KeepAliveInterval`, `PacketSize`): a non-negative integer; a non-numeric or negative
  value is a hard error (`E_FAIL`). Range handling then differs per key, matching
  msodbcsql: `ConnectRetryCount` (0–255) and `ConnectRetryInterval` (1–60) are
  **range-validated at parse time and rejected** when out of range, while nonzero
  `PacketSize` is **clamped** to 512–32768 when mapped onto the `ClientContext`
  (`apply_connection_params` in `driver_connect.rs`). `PacketSize=0` is the
  unspecified sentinel: it leaves any nonzero pre-connect
  `SQL_ATTR_PACKET_SIZE` seed unchanged; without one, the protocol client uses
  its default. While connected, the getter reports the resolved size requested
  at login, not the server's ENVCHANGE-negotiated size. After disconnect, it
  reports the application-set attribute or default again, including `0`; a
  connection-string override does not persist onto the next connection.
  `KeepAlive`/`KeepAliveInterval` saturate on the ×1000 seconds→ms conversion.
- **`Authentication`**: delegated to `is_recognized_keyword`
  (`odbc_supported_auth_keywords.rs`) so the accept/reject set never drifts from
  mssql-tds. An empty value is a recognized reset.
- **`AttachDBFileName`**: rejects values longer than `_MAX_PATH` UTF-16 code
  units (260 on Windows, `FILENAME_MAX` on Unix), matching msodbcsql's
  `IsAttrStrValid` check of `KEY_ATTACHDB`'s `cLimitSize`. This keeps the
  connection-string path subject to the same maximum as the attach attribute.

Pass-through string keys (`Server`/`Addr`/`Address`, `Database`, `UID`, `PWD`,
`APP`, `ServerSPN`, `HostnameInCertificate`, `ServerCertificate`) are stored verbatim
with no value validation. msodbcsql additionally rejects an `APP` longer than 128
characters; that cap is not reproduced here.

## Keys we recognize but do not act on

`KNOWN_IGNORED_KEYS` mirrors the non-acted-on entries of msodbcsql's `x_rgLookup`
table (synonyms and deprecated keys included) so that recognized-but-unsupported
keys stay silent. Notably, unlike ADO.NET / OLE DB, the msodbcsql ODBC parser does
**not** recognize `Initial Catalog`, `User Id`, or `Password`; those are treated as
unknown keys here, matching the driver.

Known keyword-table follow-ups: native accepts `ConnectTimeout` (login timeout)
and the aliases `MultipleActiveResultSets` and `WorkstationID`; the Rust parser
currently reports them as unknown (`01S00`). `VectorTypeSupport` is mapped; its
duplicate `KNOWN_IGNORED_KEYS` entry is not used.

## Intentional non-goals

The C++ parser has a few behaviors that are artifacts of its fixed-size buffers
rather than deliberate contract, and are **not** reproduced:

- The general `MAXPATHLEN` (261) value-length cap and per-key length limits for
  pass-through strings are not reproduced. `AttachDBFileName` is the explicit
  exception described under [Value validation](#value-validation).
- The `MAXKEYLEN` (31) key-length cap has no observable effect (no mapped key is
  that long), so it is omitted.

## Tests

Exhaustive unit tests live in the `#[cfg(test)] mod tests` block of
`connection/connection_string_parser.rs` and cover every quirk in the divergence
table above plus
value validation, first-wins duplicates, whitespace fidelity, `}}` escaping,
separator/empty-input edge cases, and the `S_OK` / `S_FALSE` / `E_FAIL` mapping.
Run them with `cargo btest` (or `cargo nextest run -p mssqlodbc`).
