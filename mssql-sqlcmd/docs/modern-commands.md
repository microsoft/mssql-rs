# Modern commands

`create mssql`, `start`, `stop` and `delete` make and manage SQL Server
containers. They are go-sqlcmd v1.11.0's commands of the same names, written in
Rust and linked into native sqlcmd. This guide is for people who change them: it
says where each part is, what differs from go-sqlcmd, and how a container
runtime is chosen and added.

## How a command runs

```text
sqlcmd create mssql ...
  native main (msodbcsql)       first argument names a modern command?
    |                           mssql_sqlcmd_modern_is_command
    v
  mssql_sqlcmd_modern_run       src/ffi.rs: UTF-16 arguments in, exit code out
    v
  modern::run                   src/modern.rs: parse, print events, report errors
    v
  modern::cli::dispatch         src/modern/cli.rs: open sqlconfig, pick the command
    v
  create / lifecycle / tags     src/modern/{create,lifecycle,tags}.rs
    v
  Profile                       src/modern/profile.rs: what the image needs
    v                           (SQL Server, Azure SQL)
    v
  RuntimeResolver               src/modern/selection.rs: which runtime, and what is
    v                           said when there is none
  RuntimeCatalog                src/container/select.rs: the choice, over providers
    v
  ContainerRuntime              src/container/engine: the Docker Engine API
                                (an adapter of its own for runtimes without it)
  SqlConnector                  src/modern/sql.rs: SQL Server through mssql-tds
```

Native sqlcmd routes before it touches its signal handlers or resources: a
modern command is not the sqlcmd application, and Ctrl+C must end it.

Everything a command reaches outside the process for is behind a trait in
`modern::environment::Environment` (`RuntimeResolver`, `SqlConnector`,
`UrlProbe`, `Prompt`, `Clock`, and a port check), so `modern::testing::Harness`
runs the commands against fakes, and a wait takes no time in a test.
`modern/ready.rs` is the one place that waits for SQL Server, and
`modern/shell.rs` writes the commands the messages tell the user to type.

## What is the same as go-sqlcmd

- The commands, aliases, options and their defaults.
- The sqlconfig file: keys, layout and the `none` and `dpapi` (Windows) password
  encodings. Each tool reads and manages what the other wrote.
- The flow of `create`: license check, early checks of `--using` and
  `--user-database`, pull, create and start, save the context, wait for the
  `The default language` log line, create the login, disable `sa`, restore the
  backup.
- The messages and the exit codes: 0, or 1 with `Error: <message>` on standard
  error and the hints before it.

## What differs

- **Waiting for SQL Server is bounded.** go-sqlcmd's `create` waits for the
  `The default language` log line with no time limit, and logs in once. Here one
  deadline of 5 minutes covers the wait for the line and the logins that follow,
  which are tried again every 2 seconds (each given no more than 30 seconds, and
  no more than what is left). It ends sooner when the container stops. When it
  runs out, the error says so, and the hints say how to look at the container
  (`<tool> logs <id>`) and how to remove it. The context is kept, as before, so
  `delete` can find the container. `start`, which go-sqlcmd does not make wait,
  waits in the same way, with the context's saved login, and says `Waiting for
  SQL Server to accept connections` once (a context with no saved login is
  started without the wait, and a warning says so). The code is
  [`modern/ready.rs`](../src/modern/ready.rs), shared by `create`, `start` and
  `delete`; its clock is in `Environment`, so the tests wait no time.
- **`delete` and a container that is not running.** go-sqlcmd looks for the
  container among the running ones only, so a stopped container is left behind
  with a warning, while its context, the only record of the container and of the
  runtime it is in, is removed, and the command reports success. Here `delete`
  without `--force` stops with an error, before it asks or touches anything, and
  suggests starting the container (`sqlcmd start`) and deleting again, or
  `--force`. With `--force` only the context is removed and the container is
  left in place, and the warning names the container, the runtime's address and
  the command to remove it (`docker rm <id>`, `podman rm <id>`), and says the
  saved login and runtime are gone. A container the runtime no longer has is
  not an error: its context is removed, as in go-sqlcmd.

- **Secrets.** A container's environment goes to the runtime in the body of the
  request to its API, on this computer, so the SQL Server passwords are never
  on a command line other users can read.
- **A runtime other than Docker.** go-sqlcmd drives Docker through its SDK and
  reads only `DOCKER_HOST`. These commands drive any engine that speaks the
  Docker Engine API, and read Docker's contexts as well. See
  [Container runtimes](#container-runtimes).
- **Statements.** User, database and password values are escaped where they go
  into T-SQL (`]` as `]]`, `'` as `''`); go-sqlcmd does not escape them. The new
  login's database owner is bracketed too.
- **`sqlconfig`** is written readable by its owner only, through a private file
  that replaces the old one, and changes are made under a lock on the file, so
  commands run at the same time do not lose each other's contexts.
- **`delete`** keeps the endpoint and user another context uses, and leaves the
  container alone while another context uses its endpoint or the same
  container. It checks the container for user databases, with the context's
  saved login, and stops until `--force` when it cannot be sure there are none:
  1. it waits (up to a minute) for a SQL Server that is still starting;
  2. it asks whether the login sees every database, as a member of `sysadmin`
     or with `ALTER ANY DATABASE`, because the catalog of a login that sees
     fewer is missing databases, and does not trust it if not;
  3. it lists the databases other than SQL Server's own, whatever their files
     are called;
  4. it searches for `.mdf` files. The search's output has to be all there:
     output that ends in the middle of a frame, or that is longer than 16 MiB,
     is an error, never a shorter list, and a search that does not list SQL
     Server's own `master.mdf` proves nothing either.

  go-sqlcmd only searches. The runtime is asked and the check made before the
  `sqlconfig` file is locked; under the lock `delete` only checks that the
  context is still the one that was checked (same container, runtime, endpoint
  and login), and then stops and removes the container and the context, each
  call with a deadline of its own (the runtime answers within a minute, a stop
  within 150 seconds), so that a runtime that stalls cannot hold up the other
  commands for long.
- **Nothing waits for ever.** A connection to SQL Server is given 30 seconds, and
  a batch 30 seconds (a session whose batch timed out is not used again); a
  restore is given an hour. A request to the container runtime is given a
  minute to answer, and a minute to send an answer that has an end (JSON and
  errors). A command run in the container (`find`, the `--using` download) has
  one deadline over starting it, reading its output and learning its exit
  code: five minutes, and half an hour for the download. The download's
  progress and a container's log are streams, and end with their work, or with
  the time that `create` gives the log.
- **Messages from the server** (`PRINT`, a restore's progress) are shown when
  each result of a batch is finished and when it ends or fails, not while a
  statement runs: the TDS client hands them over only when a call returns.
- **Commands to paste** are quoted for the shell they will go to. They also name
  the engine the container is in (`docker --host <address>`, `podman --url
  <address>`). Podman takes no pipe address and a pipe does not say which
  connection Podman's command uses, so for a Podman reached by a pipe no command
  is printed: the message names the runtime's address and says to use your
  container tool connected to it. On Windows a
  value that cmd or PowerShell expands inside double quotes (`%`, `$`, `` ` ``,
  `"`, `^`, `&`, `|`, `<`, `>`, `!`) cannot be written for both, so the command
  is written for PowerShell, in single quotes, and the hint says `(PowerShell)`.
- **Next steps** printed by `create` connect with this sqlcmd
  (`sqlcmd -S 127.0.0.1,<port> -U <user> -C`; `-C` trusts the container's own
  certificate, and the password is asked for), and say which hints are
  go-sqlcmd's: this sqlcmd has no `query` or `config` yet. Because the connect
  hints ask for a password that go-sqlcmd's `query` would read from the saved
  login, one more line says where the generated password is: in the sqlconfig
  file, base64 encoded (`--password-encryption none`) or protected for the
  Windows user (`dpapi`, which only go-sqlcmd's `config connection-strings` can
  show), and that sqlcmd asks for it or reads `SQLCMDPASSWORD`. The password
  itself is never printed. The line goes away when the modern `query` command
  exists.
- **A restored backup** gets its files under `/var/opt/mssql/data/restored`,
  named after the database and the file id, whatever paths the backup came
  with; the folder keeps them apart from the files of a `--user-database`.
- **A download that fails inside the container** (`wget`) is reported as such,
  where go-sqlcmd goes on and fails in the restore.
- **`sqlcmd create mssql --help` and errors** use `clap`: the wording of usage
  and parse errors is `clap`'s, and in English. `sqlcmd --help` (the long flag
  only: `-h` is the classic headers option, and there is no `help` command)
  lists the modern commands and points to `sqlcmd -?` for the classic options.
  `--sqlconfig` and `--verbosity` work before the command as well as after it:
  the first argument being one of them is enough for native sqlcmd to hand the
  line over, as classic sqlcmd has neither.
- **`--verbosity 3` and `4`** print this crate's debug and trace events as
  `DEBUG: ...` and `TRACE: ...` lines, with secrets masked. The TDS driver's own
  events are not printed at any level: at debug level it dumps every packet,
  and the login packet carries the password only obfuscated.
- **`get-tags`** lists the tags of the image `--registry` and `--repo` name.
  go-sqlcmd always lists those of `mssql/server`. The registry is reached over
  HTTPS without signing in, so it works for registries that list their tags to
  everyone, as `mcr.microsoft.com` does.
- **An Azure SQL Database container** is made with
  `--repo mssql/azure-sql-db-server`. See [Azure SQL container](#azure-sql-container).
- **Not here yet:** the `open ads` hint of `create`, and `config`, `query`,
  `open` and `completion`.

## Azure SQL container

```text
sqlcmd create mssql --repo mssql/azure-sql-db-server --accept-eula
sqlcmd create mssql --repo mssql/azure-sql-db-server get-tags
```

There is no command or option of its own: the repository chooses a *profile*
(`src/modern/profile.rs`), read from the image's name, for `create` and again
for `delete`, which needs it too. The Azure SQL image
(`mcr.microsoft.com/mssql/azure-sql-db-server`, one tag, `latest`, for `amd64`
and `arm64`) is not SQL Server in a box, so what `create` does differs:

| | SQL Server (`mssql/server`) | Azure SQL (`mssql/azure-sql-db-server`) |
|---|---|---|
| Login | A login for the user of this computer, a sysadmin; `sa` is rotated and disabled | `sa` stays, and is the context's user, with the password the container was started with |
| Ready when | The `The default language` log line appears, then a login as `sa` works | A login as `sa` works (the log has no such line) |
| Environment | `ACCEPT_EULA`, `MSSQL_SA_PASSWORD`, `MSSQL_COLLATION` | `ACCEPT_EULA`, `MSSQL_SA_PASSWORD` |
| Platform | `linux/amd64`, or `--architecture` | The runtime's own, unless `--architecture` is given |
| Port published on | Every address | `127.0.0.1` only |
| `--using`, `--user-database`, `--collation`, `--errorlog-wait-line` | Work | Refused before anything is downloaded |

Both wait on the one deadline of 5 minutes described above, with a login tried
every two seconds, and not once the container has stopped; `start` waits for the
saved login (`sa`'s) in the same way.

What the image was seen to do (Docker Desktop, Windows, 2026-12; image
`18.0.256.6210`), which is why:

- It needs `ACCEPT_EULA=Y` and `MSSQL_SA_PASSWORD`; the port is `1433`.
  `MSSQL_PID` is set to `SqlDbDev` in the image.
- `sa` logs in over TDS from this crate with the same options as for SQL Server
  (encryption off unless the server insists, certificate trusted).
  `SERVERPROPERTY('EngineEdition')` is `5`, Azure SQL Database.
- It takes about ten seconds to accept logins. Until then a login is refused
  (`Login failed for user 'sa'`) or the connection is, so nothing but a login
  says it is up. Its log has no `The default language` line.
- Started with `MSSQL_COLLATION`, even with the default value, SQL Server exits
  (code 255) without a message. The collation is
  `SQL_Latin1_General_CP1_CI_AS`, so `--collation` is refused unless it is that.
- `sa` is not in `sys.server_principals`: it cannot be altered or disabled, and
  `ALTER LOGIN ... DEFAULT_DATABASE` is not supported. So the login for the
  user is not made, and `--user-database`, which sets a default database for it,
  is refused. `CREATE DATABASE` works as `sa`, and the new database shows in
  `sys.databases` (`database_id` 6 or more).
- `RESTORE` is not supported, so `--using` is refused.
- `find`, `bash` and the SQL tools exist in the image. Its data folder is
  `/var/opt/mssql/data`, as SQL Server's, and has one file more that is not a
  user's database, `sqldbdev_logical_master.mdf`.
- `stop` and `start` work, and `sa` logs in again after the container is back.

`delete` finds the profile from the context's image. Its safety check logs in
with the context's login, which is `sa`, lists `sys.databases` for databases
with `database_id` above 4, and then searches the container for `.mdf` files:
the Azure SQL profile counts `sqldbdev_logical_master.mdf` among SQL Server's own.
A container made with another name for the image (a mirror with a different
repository name) is taken for SQL Server, and `delete` then refuses over the
logical master until `--force`: it errs on the side of not deleting.

`sa`'s password stays in the container's environment, which anyone who can use
the runtime can read, as it always was; that is why the port is published on
this computer only.

## Container runtimes

`create mssql` works with the runtime it finds, or the one it is told to use
with `--runtime`. One adapter drives every runtime that speaks the Docker Engine
API, which is Docker and Podman and any engine that follows them. How a runtime
is chosen and found, how it is identified, the time limits on it, and how one is
added, are in [Container runtimes](container-runtimes.md); this is what the
commands add to that.

### Choosing a runtime

`create mssql --runtime <value>`, where the value is:

| Value | Means |
|---|---|
| `auto` (the default) | Find one: what the user's settings name, else the first runtime found at the usual addresses. |
| `docker`, `podman` | The runtime that says it is that, wherever it is found. |
| an address | The runtime there: `npipe:////./pipe/podman-machine-default`, `unix:///run/user/1000/podman/podman.sock`, `tcp://127.0.0.1:2375`. Any runtime with the Docker Engine API works this way, known or not. |

A runtime that cannot be reached is not replaced by another one. If the
configured runtime is down, `create` says so and names the others that are
running; if a name matches nothing running, it lists what is running. `create`
prints which runtime it uses, and the others it found. Where more than one
found runtime has a name, or the name is not one `--runtime` accepts, the hint
to choose one gives its address (`--runtime unix:///run/podman/podman.sock`)
and not the name. The address saved with a container is the runtime's canonical
one.

Only a runtime on this computer is used: `create` connects to the port the
container publishes here, which is not where a remote engine publishes it.
`ssh://`, `https://` and non-local `tcp://` addresses are refused.

### Where a container's runtime is kept

`start`, `stop` and `delete` go to the runtime the container was made in, which
the context keeps with the container:

```yaml
container:
  id: 19072a89...
  image: mcr.microsoft.com/mssql/server:2022-latest
  runtime:
    provider: engine
    address: npipe:////./pipe/dockerDesktopLinuxEngine
    name: docker
```

They do not look for another runtime, and say so when theirs is not running. A
container with no `runtime` (go-sqlcmd made it, or sqlcmd did before this was
kept) is looked for as a new container's runtime is. go-sqlcmd reads a file
with the key and ignores it, and drops it when it next saves the file, after
which sqlcmd looks for the runtime again.

### What was run against

The engine adapter is tested against scripted engines, and against real ones
with `tests/container_runtimes_live.rs` and `tests/modern_live.rs` (both
`#[ignore]`: they need a runtime, and the second downloads SQL Server and the
Azure SQL image):

- Docker Desktop and Podman on Windows, through their pipes, by name, by
  address and with `auto`: the whole of `create` (with `--user-database` and
  `--using`), `stop`, `start` and `delete`, including `delete` of a container
  that is not running, with and without `--force`.
- Docker on Linux, through `/var/run/docker.sock`.
- The Azure SQL container, on Docker Desktop on Windows: `create`, a login as
  `sa` over TDS, `stop`, `start`, a login again, and `delete` with and without
  a user database (`tests/modern_live.rs`). On Podman, only that a port
  published on `127.0.0.1` is reached from Windows.

Not run yet: Podman on Linux, the Azure SQL container on Podman, on `arm64` and
on Linux, anything on macOS, and the sockets listed for them.

### Adding a runtime

See [Adding a runtime](container-runtimes.md#adding-a-runtime): a provider is
registered in `RuntimeCatalog::standard`, and nothing in these commands
changes.
