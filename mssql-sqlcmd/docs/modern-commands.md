# Modern commands

`create mssql`, `start`, `stop` and `delete` make and manage SQL Server
containers. They are go-sqlcmd v1.11.0's commands of the same names, written in
Rust and linked into native sqlcmd. This guide is for people who change them: it
says where each part is, what differs from go-sqlcmd, and how to add a container
tool.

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
  ContainerRuntime              src/container: Docker through its command line
  SqlConnector                  src/modern/sql.rs: SQL Server through mssql-tds
```

Native sqlcmd routes before it touches its signal handlers or resources: a
modern command is not the sqlcmd application, and Ctrl+C must end it.

Everything a command reaches outside the process for is behind a trait in
`modern::environment::Environment` (`ContainerRuntime`, `SqlConnector`,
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

- **Secrets.** A container's environment goes to the tool in the process's
  environment (`docker create --env NAME`), so the SQL Server passwords are
  never on a command line other users can read.
- **Statements.** User, database and password values are escaped where they go
  into T-SQL (`]` as `]]`, `'` as `''`); go-sqlcmd does not escape them. The new
  login's database owner is bracketed too.
- **`sqlconfig`** is written readable by its owner only, through a private file
  that replaces the old one, and changes are made under a lock on the file, so
  commands run at the same time do not lose each other's contexts.
- **`delete`** keeps the endpoint and user another context uses, and leaves the
  container alone while another context uses its endpoint. A search for user
  databases that fails or does not list SQL Server's own databases stops the
  deletion until `--force`.
- **A restored backup** gets its files under `/var/opt/mssql/data`, named after
  the database and the file id, whatever paths the backup came with.
- **A download that fails inside the container** (`wget`) is reported as such,
  where go-sqlcmd goes on and fails in the restore.
- **`sqlcmd create mssql --help` and errors** use `clap`: the wording of usage
  and parse errors is `clap`'s, and in English. `sqlcmd --help` lists the modern
  commands and points to `sqlcmd -?` for the classic options.
- **Not here yet:** the `open ads` hint of `create`, and `config`, `query`,
  `open` and `completion`.

## Adding a container tool

1. Add a `RuntimeKind` variant and its `program()` in `container/runtime.rs`.
2. If the tool takes `docker`'s arguments, `CliRuntime::new(kind, runner)` is
   all there is; otherwise give `CliRuntime` the tool's flags where they
   differ (`create_args`, `pull_args`, the `inspect` format) or add a second
   implementation of `ContainerRuntime`.
3. Choose the tool in `modern::run` (today `CliRuntime::docker()`).
4. Record which tool made a container in the context
   (`ContainerDetails`), because a container id only means something to the tool
   that made it.
5. Test the arguments with the fake runner in `container/cli.rs`, the output
   parsing with output captured from the real tool.
