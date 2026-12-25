<!--
Included as the mssql-sqlcmd NuGet package README by
.pipeline/scripts/pack-mssql-sqlcmd.ps1. Changes appear in newly published
packages. Keep content user-facing and links absolute for package-feed pages.
-->

# mssql-sqlcmd

Rust components linked into native (ODBC) sqlcmd through a C ABI. This package
is a static library for native integrations, not a standalone sqlcmd executable,
ODBC driver, or managed .NET API.

## Package contents

```text
include/mssql_sqlcmd.h
runtimes/<rid>/native/mssql_sqlcmd.lib   (Windows)
runtimes/<rid>/native/libmssql_sqlcmd.a  (Linux, macOS)
runtimes/<rid>/native/native-static-libs.txt
```

| Platform | Runtime identifiers |
|---|---|
| Windows | `win-x64`, `win-x86`, `win-arm64` |
| Linux glibc | `linux-x64`, `linux-arm64` (manylinux_2_28 baseline) |
| Linux musl | `linux-musl-x64`, `linux-musl-arm64` (dynamic C runtime) |
| macOS | `osx-x64`, `osx-arm64` |

Restore the NuGet package from your configured feed, include `mssql_sqlcmd.h`,
and link the archive for your runtime **plus the system libraries listed in
`native-static-libs.txt`**. Rust dependencies are compiled into the archive.

On Linux the archive does not link OpenSSL: it loads `libssl.so.4`, else
`libssl.so.3`, else `libssl.so.1.1` (the ODBC driver's order), when TLS is first
used, so one build links and runs with any of these versions, and an executable
that links it does not need OpenSSL to start. Without OpenSSL installed, only TLS
connections are unavailable. The archive defines OpenSSL's function names itself,
so do not also link `libssl` or `libcrypto` into the same executable, and do not
export the archive's symbols (`-rdynamic`): either lets OpenSSL bind to these
definitions and mix two OpenSSL versions in one process.

macOS consumers must target macOS 10.15 or later (11.0 or later for Apple
Silicon), matching the archive's default-enabled Network.framework dependency.
The package does not supply automatic MSBuild integration.

## JSON output

The formatter collects batches, result sets, row counts, server lists
(`sqlcmd -L`), and diagnostics into
a versioned JSON document. Query output and the diagnose report start with the
same header (`contractVersion`, `sqlcmd`, `connection`, `startTime`,
`durationMs`, `executionStatus`, the outcome and `exitCode`) and list what the
run produced in one typed `output` array. A run that produced an error
is `failed` whatever its exit code, and an error has a stable `category`.
SQL values are strings, SQL NULL is JSON `null`,
and batch text is included only when echo is enabled (`-e`).

The whole document is buffered until exit. Peak memory includes collected
values, rendered UTF-8, and the UTF-16 copy returned to sqlcmd; use streaming
text output for very large results.

See the [JSON output contract](https://github.com/microsoft/mssql-rs/blob/main/mssql-sqlcmd/docs/json-output.md)
for the schema, status fields, and an example.

## Diagnose

`sqlcmd diagnose` checks, from the bottom up, that a connection can be made
and, when it cannot, where and why, depth by depth (`--depth`), as a text or
JSON (`--format json`) report with an exit code per outcome. Its output may
contain server names, host names and IP addresses as they are; review it before
sharing it. The checks that connect use `mssql-tds`, which is 64-bit only, so
`win-x86` builds leave diagnose out: there `mssql_sqlcmd_diagnostics_run`
returns `MSSQL_SQLCMD_UNSUPPORTED`.

Unix Kerberos diagnostics preserve the SPN's TCP port and match cached service
tickets without discarding port or instance suffixes.

See the [diagnose reference](https://github.com/microsoft/mssql-rs/blob/main/mssql-sqlcmd/docs/diagnose.md)
for the depths, the report, the exit codes and what is shown or labelled.

## Modern commands

`sqlcmd create mssql`, `start`, `stop` and `delete` (also `install`, `uninstall`,
`drop`, `remove`) make and manage SQL Server containers, as go-sqlcmd's do.
Native sqlcmd hands them the command line through `mssql_sqlcmd_modern_run`
when its first argument names one, is `--help` (which lists them), or is
`--sqlconfig` or `--verbosity` (which may come before the command)
(`mssql_sqlcmd_modern_is_command`); the
classic options never reach this crate. They keep their state in
`~/.sqlcmd/sqlconfig` in go-sqlcmd's format, so either tool can manage the
containers the other made. They use the container runtime they find, or the one
`--runtime` names or gives the address of: Docker, Podman and any engine with
the Docker Engine API (a runtime with an API of its own plugs in through an
adapter). A container keeps the runtime it was made in. Like
diagnose, the modern commands need `mssql-tds` and are left out of `win-x86`
builds.

See the [modern commands guide](https://github.com/microsoft/mssql-rs/blob/main/mssql-sqlcmd/docs/modern-commands.md)
for how they differ from go-sqlcmd and what they wait for, and the
[container runtimes guide](https://github.com/microsoft/mssql-rs/blob/main/mssql-sqlcmd/docs/container-runtimes.md)
for how a runtime is chosen and how to add one.

## Localization

The diagnose reports, text and JSON, follow the locale native sqlcmd resolved
(passed through `mssql_sqlcmd_set_locale`) or the environment, in the 10
languages sqlcmd's Windows installer ships `SQLCMD.rll` in; any other language
falls back to `en-US`. In the JSON document only sqlcmd's prose is translated:
its keys, ids, codes and statuses are the same in every locale.

See the [localization guide](https://github.com/microsoft/mssql-rs/blob/main/mssql-sqlcmd/docs/localization.md)
for how sqlcmd's text is translated end to end: the message catalogs, how translations reach the package and native sqlcmd, how the language is chosen, and what is not localized.

## Telemetry

The library sends one privacy-safe usage event per run directly to Application
Insights. It is on by default (the destination is built in) and
`SQLCMD_TELEMETRY_OPTOUT` set to `1`, `true` or `yes` turns it off;
`SQLCMD_TELEMETRY_CONNECTION_STRING` overrides the destination for testing. The
fields are a proposal until the privacy review is done. See the
[telemetry architecture](https://github.com/microsoft/mssql-rs/blob/main/mssql-sqlcmd/docs/telemetry.md)
for the notice text, the C ABI, the proposed schema, privacy rules, bounded
shutdown, and exact Application Insights envelope behavior.

## Build from source

From the repository root:

```sh
cargo build -p mssql-sqlcmd --release
cargo rustc -p mssql-sqlcmd --release --lib -- --print native-static-libs
```

The archive is written to `target/release`. For packaging and release
procedures, see the
[maintainer guide](https://github.com/microsoft/mssql-rs/blob/main/docs/mssql-sqlcmd-release-management.md).

## License

MIT
