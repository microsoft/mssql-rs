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
`UrlProbe`, `Prompt`, and a port check), so `modern::testing::Harness` runs the
commands against fakes.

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
- go-sqlcmd's behaviour that is probably a bug (plan decision D9): `create`
  waits for SQL Server without a time limit, and `delete` looks for the
  container among the running ones only, so a stopped container is left behind
  with a warning, while its context is removed.

## What differs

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
  container. It asks SQL Server, with the context's saved login, for databases
  other than its own, whatever their files are called, and then searches for
  `.mdf` files. It waits for a SQL Server that is still starting, and stops
  until `--force` when it cannot ask or the search fails or does not list SQL
  Server's own databases. go-sqlcmd only searches.
- **Next steps** printed by `create` connect with this sqlcmd
  (`sqlcmd -S 127.0.0.1,<port> -U <user>`), and say which hints are
  go-sqlcmd's: this sqlcmd has no `query` or `config` yet.
- **A restored backup** gets its files under `/var/opt/mssql/data`, named after
  the database and the file id, whatever paths the backup came with.
- **A download that fails inside the container** (`wget`) is reported as such,
  where go-sqlcmd goes on and fails in the restore.
- **`sqlcmd create mssql --help` and errors** use `clap`: the wording of usage
  and parse errors is `clap`'s, and in English. `sqlcmd --help` lists the modern
  commands and points to `sqlcmd -?` for the classic options.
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
| Ready when | The `The default language` log line appears (no time limit) | A login as `sa` works: tried every two seconds, up to 90 times, and not once the container has stopped |
| Environment | `ACCEPT_EULA`, `MSSQL_SA_PASSWORD`, `MSSQL_COLLATION` | `ACCEPT_EULA`, `MSSQL_SA_PASSWORD` |
| Platform | `linux/amd64`, or `--architecture` | The runtime's own, unless `--architecture` is given |
| Port published on | Every address | `127.0.0.1` only |
| `--using`, `--user-database`, `--collation`, `--errorlog-wait-line` | Work | Refused before anything is downloaded |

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
API, which is Docker and Podman and any engine that follows them; a runtime that
does not has an adapter of its own.

### Choosing a runtime

`create mssql --runtime <value>`, where the value is:

| Value | Means |
|---|---|
| `auto` (the default) | Find one, as below. |
| `docker`, `podman` | The runtime that says it is that, wherever it is found. |
| an address | The runtime there: `npipe:////./pipe/podman-machine-default`, `unix:///run/user/1000/podman/podman.sock`, `tcp://127.0.0.1:2375`. Any runtime with the Docker Engine API works this way, known or not. |

With `auto`, the first that applies is used, and nothing after it is looked at:

1. What the user's own settings name: the `DOCKER_HOST` environment variable,
   else the current Docker context (`DOCKER_CONTEXT`, else `currentContext` in
   `~/.docker/config.json`, read from the context store).
2. The first runtime found at the addresses engines listen on by default, in the
   order Docker, Podman: on Windows the pipes `dockerDesktopLinuxEngine`,
   `docker_engine` and `podman-machine-default`; on Linux and macOS the sockets
   that exist.

What answers at an address says what it is: the `Server` header of
`GET /version` is `Docker/...` for Docker and `Libpod/...` for Podman. The name
is never taken from the address, because it can mislead: a Podman machine
answers on the default Docker pipe, and Docker Desktop keeps its engine on a
pipe of its own, so with both running the default pipe is Podman's. One engine
found at two addresses is listed once.

A runtime that cannot be reached is not replaced by another one. If the
configured runtime is down, `create` says so and names the others that are
running; if a name matches nothing running, it lists what is running. `create`
prints which runtime it uses, and the others it found.

The API version used is the newest both sides know, between 1.40 (Docker 19.03,
Podman 3.4) and 1.45. A
Docker rejects a version newer than its own; Podman answers any. An engine
outside that range is refused with both versions in the message.

Only a runtime on this computer is used (a socket, a pipe, or a loopback TCP
port): `create` connects to the port the container publishes here, which is not
where a remote engine publishes it. `ssh://`, `https://` and non-local `tcp://`
addresses are refused.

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
  `--using`), `stop`, `start` and `delete`.
- Docker on Linux, through `/var/run/docker.sock`.
- The Azure SQL container, on Docker Desktop on Windows: `create`, a login as
  `sa` over TDS, `stop`, `start`, a login again, and `delete` with and without
  a user database (`tests/modern_live.rs`). On Podman, only that a port
  published on `127.0.0.1` is reached from Windows.

Not run yet: Podman on Linux, the Azure SQL container on Podman, on `arm64` and
on Linux, anything on macOS, and the sockets listed for them.

### Adding a runtime

A runtime is added as a [`RuntimeProvider`](../src/container/provider.rs) in
`container/`, and registered in `RuntimeCatalog::standard`. A provider says
which names it answers to, finds the runtimes it drives without being told where
(each already asked what it is), takes an address the user typed if it deals in
them, and opens a runtime as a `ContainerRuntime`. Nothing that uses a runtime
changes: the choice, the message, the saved destination and the commands are the
same for every provider.

- **A runtime with the Docker Engine API** needs no code if it uses the default
  address, a Docker context or `DOCKER_HOST`, or the user gives its address. It
  needs code when it behaves differently from Docker's API, or has to be found
  at an address that is not on the list in `container/engine/locate.rs`.
- **A runtime with only a command line, or an API of its own** (WSL containers,
  Apple Containers) needs a provider. `CliRuntime` drives a runtime through its
  command line: add the tool to `RuntimeKind` and give the provider its flags and
  output. `ContainerRuntime::sql_endpoint` lets a runtime that does not publish
  ports on this computer say where SQL Server is reached.
- Test the adapter against output captured from the real runtime, and the
  provider with `container/select.rs`'s fakes.
