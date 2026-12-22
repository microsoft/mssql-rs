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
  a batch 30 seconds (a session whose batch timed out is not used again). A
  request to the container runtime is given a minute to answer, and a minute to
  send an answer that has an end (JSON and errors); the download's progress and
  a container's log are streams, and end with their work, or with the time that
  `create` gives the log.
- **Commands to paste** are quoted for the shell they will go to. On Windows a
  value that cmd or PowerShell expands inside double quotes (`%`, `$`, `` ` ``,
  `"`, `^`, `&`, `|`, `<`, `>`, `!`) cannot be written for both, so the command
  is written for PowerShell, in single quotes, and the hint says `(PowerShell)`.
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
- **Not here yet:** the `open ads` hint of `create`, and `config`, `query`,
  `open` and `completion`.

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
pipe of its own, so with both running the default pipe is Podman's.

What a runtime is, is where it is. The address is its identity: the socket path
with its links followed (`/var/run/docker.sock` and `/run/docker.sock` are one
runtime when one is a link to the other), the pipe name without regard to case.
The name and version a runtime reports only label it. Two daemons that answer
alike at two addresses, as a rootful and a rootless Podman do, are two runtimes;
so is a Podman machine's engine reached on both the default Docker pipe and its
own, which is listed at both. Where more than one found runtime has a name, or
the name is not one `--runtime` accepts, the hint to choose one gives its
address (`--runtime unix:///run/podman/podman.sock`) and not the name. The
address saved with a container is this canonical one.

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
`#[ignore]`: they need a runtime, and the second downloads SQL Server):

- Docker Desktop and Podman on Windows, through their pipes, by name, by
  address and with `auto`: the whole of `create` (with `--user-database` and
  `--using`), `stop`, `start` and `delete`, including `delete` of a container
  that is not running, with and without `--force`.
- Docker on Linux, through `/var/run/docker.sock`.

Not run yet: Podman on Linux, anything on macOS, and the sockets listed for them.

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
