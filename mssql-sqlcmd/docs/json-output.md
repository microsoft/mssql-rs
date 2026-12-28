# sqlcmd JSON output

Output contract implemented by
[`mssql-sqlcmd`](https://github.com/microsoft/mssql-rs/blob/main/mssql-sqlcmd/README.md).

Native sqlcmd hands each piece of output to a JSON document instead of printing
it — the batches it sends, result sets and rows, row counts, server messages —
and renders the document once, at exit, with the connection details, timing,
status and exit code. The document uses `contractVersion` 1.0. It is written
with `serde_json`, indented, with each row and column description on one line; shown here more
compactly:

```json
{
  "contractVersion": "1.0",
  "sqlcmd": { "version": "18.7.0001.1", "platform": "win-x64" },
  "connection": { "server": "tcp:localhost,1433", "database": "master", "authentication": "SqlPassword",
                  "user": "app", "encrypt": true, "encryptMode": "mandatory", "trustServerCertificate": false,
                  "serverVersion": "17.00.4085", "connectMs": 167 },
  "startTime": "2026-10-03T04:17:02.118Z",
  "durationMs": 178,
  "executionStatus": "completed",
  "operationOutcome": "succeeded",
  "exitCode": 0,
  "output": [
    { "type": "batch", "index": 1, "durationMs": 7, "text": "SELECT id, price FROM t;\nPRINT 'done';\n" },
    { "type": "resultSet",
      "columns": [ { "ordinal": 0, "name": "id", "driverType": "int", "precision": 10, "scale": 0, "nullable": false },
                   { "ordinal": 1, "name": "price", "driverType": "decimal", "precision": 10, "scale": 2, "nullable": true } ],
      "rows": [ ["1", "9.99"], ["2", null] ],
      "rowsAffected": 2 },
    { "type": "message", "text": "done" }
  ]
}
```

Messages emit `number`, `severity` and `state` only for server errors (a driver
error has its `number` when it gave one), and `sqlState` and `category` only on
errors. Consumers must not assume these fields are present on every message.
Query output and diagnostic reports both retain version 1.0 while the feature is
unreleased; there is no released-contract migration. The `sqlcmd` and
`connection` objects, and the error `category`, are the same in both documents
(see the [diagnose report](diagnose.md#json-output)).

- **Header.** `contractVersion` is `major.minor`: the major version changes only
  for an incompatible change to a released contract. Unreleased changes keep
  the initial version. `platform` is the runtime (`win-x64`,
  `linux-musl-arm64`, ...). `startTime` (UTC) and `durationMs` cover the whole
  run.
- **Connection.** `server` and `authentication` are `null` when unknown;
  `database` (the one in use once connected, otherwise the one named) is left
  out when there is none. `user` is the login name of a SQL login (`-U`), and
  is left out for any other login. `encrypt` is whether the
  connection was encrypted, and is left out when no session was established
  (a connection that failed, `-L`) or when sqlcmd cannot tell: with
  `-N` `optional` the driver does not say whether the server asked for
  encryption. `encryptMode` (`mandatory`, `optional` or `strict`) and
  `trustServerCertificate` are what was asked for (`-N`, `-C`); with strict
  encryption (`-Ns`), which validates the certificate whatever `-C` asked,
  `trustServerCertificate` is `false`. `connectMs` and
  `serverVersion` appear once connected, `serverVersion` when the driver
  supplies it.
- **Status.** `executionStatus` says whether sqlcmd carried out the run:
  `completed`, `canceled` (Ctrl+C) or `invalidInvocation` (the command line was
  rejected). `operationOutcome` is `succeeded`, `failed`, `canceled` or
  `notExecuted`. The operation is `failed` when the run produced an `error`
  entry (a SQL error, a timeout, a connection or login failure) or exited with
  a non-zero code, whichever the exit code is: `exitCode` is the process exit
  code, unchanged by `--format json`, so an error that `-b` does not turn into
  an exit code is a `failed` document with `"exitCode": 0`. An informational
  message that arrives as an error does not make the operation fail, unless the
  host gave it a `category`: it is written as a `message` entry, not an `error`
  one, with the `source`, `number` and `sqlState` it came with. Informational
  means class 10 or lower, or a SQLSTATE `01xxx` warning such as the driver's
  `01S00` and `01S02`; `01000` without a SQL Server error number is still an
  error. Without any other error
  and with exit code 0 it is `succeeded`; `canceled` and `notExecuted` are as
  before.
- **Batches.** One `batch` entry per batch sent (`GO` separates batches), with
  its duration. Its `text` is included only with `-e`, as text mode echoes it
  only with `-e`, so a password in, say, `CREATE LOGIN` is not written out by
  default.
- **Performance statistics.** With `-p` or `-p1`, each non-empty batch also
  carries `"statistics": { "packetSize": 4096, "transactions": 3,
  "totalMs": 1, "averageMs": 1.0, "perSecond": 1000.0 }`.
  Both options use this same object; neither prints a statistics line outside
  the document. `GO n` is one batch with `transactions: n`; `:EXIT(query)` is
  one transaction. Timings and rates use text mode's existing calculations,
  including its minimum of 1 millisecond for total and average time.
  `packetSize` is `null` when unavailable. Without either option, `statistics`
  is absent. Empty input creates no batch or statistics.
- **Result sets.** Columns are described as the driver describes them:
  `ordinal` (from 0) and `name` (`null` when unnamed) always; `driverType`,
  `size`, `precision`, `scale` and `nullable` when the driver exposes them, and
  type names exactly as the driver reports them. Rows are positional arrays.
  Values are strings, as sqlcmd would print them: binary with a `0x` prefix,
  `-R` and `-k` applied, and cut to the same `-y`/`-Y` width as text output;
  SQL `NULL` is JSON `null`. `rowsAffected` is the result set's "(n rows
  affected)", absent under `SET NOCOUNT ON`; a statement without a result set
  gets its own entry instead, `{ "type": "rowsAffected", "count": 3 }`.
- **`FOR JSON` / `FOR XML`** output is ordinary result-set rows: one string
  per row the server returned, not parsed, combined or embedded.
- **Messages and errors** carry what the console shows for them, in its order,
  and nothing else. A message (`PRINT`, or severity 10 or less) is
  `{ "type": "message", "text": ... }`. An error SQL Server sent has the
  console's `Msg ..., Level ..., State ..., Server ..., Procedure ..., Line ...`
  header as `number`, `severity`, `state`, `server`, `procedure` and `line`, then
  its `text`. An error the driver or sqlcmd raised, printed by the console as
  `Sqlcmd: Error: <source> : <text>`, has `source` (e.g. `Microsoft ODBC Driver
  18 for SQL Server`, or `Sqlcmd`) and `text`. An error's `text` has no
  leading or trailing whitespace. An error also has the ODBC
  `sqlState` when the driver gave one, and a stable `category` for a consumer
  that cannot read the text: `authentication` (the server refused the login:
  error 18456 and its kin, SQLSTATE `28xxx`), `timeout` (SQLSTATE `HYT00` or
  `HYT01`, for a query or login time limit), `cancellation` (`HY008`),
  `connection` (SQLSTATE `08xxx`, a driver that did not load, or any other
  error that arose while connecting), `query` (SQL Server rejected a statement,
  or the driver failed while one ran) or `unsupportedOperation` (a command or
  option `--format json` does not support). It is derived in stages, the first
  that knows deciding: (1) from the error's SQL Server number and SQLSTATE
  alone, which is only a first pass and covers just the errors whose meaning
  does not depend on the context (the logins, time limits, cancellations and
  connection failures above); (2) otherwise from where the run was, for an
  error of SQL Server or the driver: the connection's while connecting, a
  statement's when SQL Server sent it or a batch has run; (3) otherwise none.
  Some errors therefore have no `category`, rather than a guessed one: an error
  of sqlcmd's own, such as an unreadable input file, whatever the run was doing
  (a failed `:CONNECT` does not make it a connection error), an error before
  any connection or batch, and every informational message. A host-supplied
  category (`unsupportedOperation`) overrides all of these. `diagnose`
  classifies its errors the same way, with the check or session an error arose
  in as the context. When SQL Server accepts the login but cannot open the
  database, the driver returns the login's 18456 with 4060 or 4064, in either
  order: that 18456 is a `connection` error in both documents, as the
  credentials were not refused. An unknown `category` passed by the host is an
  invalid argument, not derived.
- **Server lists** (proposal, under 1.0 like the rest while unreleased).
  `sqlcmd -L` and `-Lc` (which differ only in the text "Servers:" heading)
  list the servers the platform's discovery found, without logging in or
  running a query. A successful discovery is one entry,
  `{ "type": "serverList", "servers": [ "HOST1", "HOST2\\INST" ] }`: the names
  as strings, in the order found, duplicates and any empty names kept, one per
  line. Nothing found is `"servers": []`, present and empty, which is not a
  failure. A failed discovery has no `serverList`: the errors sqlcmd reports are
  ordinary `error` entries, with the usual `exitCode` and `operationOutcome`.
  The entry is not a result set or a batch and implies no connection, so
  `connection` stays what the caller supplied (`null` for what is unknown).

  ```json
  { "type": "serverList", "servers": [ "HOST1", "HOST2\\INST", "Ünïcode" ] }
  { "type": "serverList", "servers": [] }
  ```

  A failed discovery, in a document with `"operationOutcome": "failed"` and
  `"exitCode": 1`:

  ```json
  { "type": "error", "source": "Microsoft ODBC Driver 18 for SQL Server",
    "text": "Unable to browse for servers." }
  ```

`output` entries follow the order they began. A result set contains all its
rows, so a message received between rows follows the entire result set rather
than being interleaved with its rows.

The document is written when sqlcmd exits, because it begins with details only
known then (the exit code). Until then its rows are held in memory as JSON text,
so memory grows with the output. For large result sets, peak memory is about the
size of the JSON when sqlcmd takes the document in pieces
(`mssql_sqlcmd_json_write`), and several times that when it takes it whole
(`mssql_sqlcmd_json_render`). For very large results, text output still streams.
