# Container runtimes

The container layer (`src/container/`) is what the modern commands (`create
mssql`, `start`, `stop` and `delete`) make and manage SQL Server containers
with. One adapter drives every runtime that speaks the Docker Engine API, which
is Docker and Podman and any engine that follows them; a runtime that does not
needs an adapter of its own. This guide is for people who change that layer: it
says how a runtime is chosen and how one is added.

```text
RuntimeCatalog          src/container/select.rs: the choice, over providers
  RuntimeProvider       src/container/provider.rs: finds and opens one kind
    EngineProvider      src/container/engine/provider.rs: the Docker Engine API
      locate            engine/locate.rs: where engines listen, found without asking
      client, http      engine/client.rs, http.rs: HTTP/1.1 through hyper's client
                        connection, one connection per request, over a transport
  ContainerRuntime      src/container/runtime.rs: what the commands need
    EngineRuntime       engine/runtime.rs: pull, create, start, stop, remove,
                        inspect, follow the log, run a command
```

## Choosing a runtime

A request is `auto`, a name (`docker`, `podman`) or an address.

| Request | Means |
|---|---|
| `auto` | Find one, as below. |
| a name | The runtime that says it is that, wherever it is found. |
| an address | The runtime there: `npipe:////./pipe/podman-machine-default`, `unix:///run/user/1000/podman/podman.sock`, `tcp://127.0.0.1:2375`. Any runtime with the Docker Engine API works this way, known or not. |

With `auto`, the first that applies is the choice:

1. What the user's own settings name: the `DOCKER_HOST` environment variable,
   else the current Docker context (`DOCKER_CONTEXT`, else `currentContext` in
   `~/.docker/config.json`, read from the context store). When it works, it is
   the choice and nothing else can decide it.
2. Failing that, the first runtime found at the addresses engines listen on by
   default, in the order Docker, Podman: on Windows the pipes
   `dockerDesktopLinuxEngine`, `docker_engine` and `podman-machine-default`; on
   Linux and macOS the sockets that exist (on macOS, the Podman machines' API
   sockets too: each is `<machine>-api.sock` in `$TMPDIR/podman`, or
   `/tmp/podman` when `TMPDIR` is not set).

The runtime the settings name is asked what it is once, and opened. The others
are looked at after that only so that they can be told about (`Also found: ...`,
or the list in the error when the configured one is down), never to decide.
Every runtime that is looked for is asked at the same time, so runtimes that do
not answer cost one time limit between them, not one each: 5 seconds when one
may be the choice, 2 seconds when it is only being listed.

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
own, unless the two say they are one daemon (see below). A destination (the
provider and the address) is what is kept to go back to the same runtime, and
the address in it is this canonical one, except for a socket whose resolved path
is too long to connect to (over 103 bytes): then it is the path it was given by,
a shorter link that connects, and the resolved path is only used to tell that
two addresses are one runtime.

Discovery has one exception to the address being the identity. Two different
canonical addresses that answer with the same reported identity and the same
daemon ID from `/info` are listed once, at the address found first, which is the
user's own setting when there is one: that is how one daemon reached through two
addresses, such as a Podman machine's engine on both pipes, is not shown twice.
An engine that gives no daemon ID, or whose ID differs, is never merged. This
applies only to listing what is found; a saved destination stays address-based
and is opened at exactly that address.

A runtime that cannot be reached is not replaced by another one. If the
configured runtime is down, the choice fails and names the others that are
running; if a name matches nothing running, it lists what is running.

The API version used is the newest both sides know, between 1.40 (Docker 19.03,
Podman 3.4) and 1.45. A Docker rejects a version newer than its own; Podman
answers any. An engine outside that range is refused with both versions in the
message.

Only a runtime on this computer is used (a socket, a pipe, or a loopback TCP
port): the commands connect to the port the container publishes here, which is
not where a remote engine publishes it. `ssh://`, `https://` and non-local
`tcp://` addresses are refused.

## Time limits and output

Nothing waits for ever, except what is meant to follow the runtime's work:

- A request is given a minute to answer with its status and headers
  (`ANSWER_TIMEOUT`; a stop is given 150 seconds, as an engine waits ten seconds
  for the container before it kills it), and a minute more to send a body that
  has an end, a JSON answer or an error (`BODY_TIMEOUT`).
- The progress of a download and a container's log are streams. A log wait takes
  the time its caller gives it.
- The output of a command run in a container is kept up to 16 MiB of each of
  stdout and stderr. Output that is longer, or that ends in the middle of a frame
  of the engine's stream, is a `ContainerError::IncompleteOutput`, never a
  shorter output: a caller that searches the output, as `delete` does for
  database files, must not take a part for the whole.

## Why the engine client is not `bollard`

[`bollard`](https://crates.io/crates/bollard) (0.22.0), a Docker Engine API
client, was tried in place of the adapter's own request, stream and body code
(`api.rs`, `http.rs`, `stream.rs`, `transport.rs`), keeping `locate`, the
version window, the timeouts and the trait. It was built with its default
features, `http` and `pipe`: a Unix socket, a Windows named pipe and plain TCP,
which is all this layer uses. Measured against this adapter, on linux-x64 with
the packaging script (`.pipeline/scripts/build-mssql-sqlcmd-native.sh`):

| | Own client (hyper) | With bollard |
|---|---|---|
| Crates added to `Cargo.lock` | 0 | 8: `bollard`, `bollard-stubs` (a `1.57.0-rc` release candidate), `hex`, `httpdate`, `hyper-named-pipe`, `hyperlocal`, `serde_repr`, `serde_urlencoded` (7 on Linux and macOS, 6 on Windows) |
| TLS or crypto crates added | none | none: `cargo tree -e features -i` finds no `ring`, `rustls`, `aws-lc-rs` or `aws-lc-sys`; the `native-tls`, `openssl-sys` and `hyper-tls` already there come from `reqwest` and `mssql-tds` and are unchanged |
| Packaging link check (no `libssl` needed, every OpenSSL function covered by the shim) | passes | passes |
| Licences | | Apache-2.0 and MIT; no `deny.toml` in the repository |
| `libmssql_sqlcmd.a`, release | 26,640,180 bytes | 26,314,646 bytes (−1.2%) |
| Clean release build | 115 s | 123 s (one run on a shared machine) |
| `engine/` | 12 files, 3,084 lines of code and 2,999 of tests | 9 files, 2,275 and 2,349 (−809 and −650) |

bollard's own TLS features are another matter: `ssl` brings `rustls` with the
`ring` crate that the workspace avoids, and `aws-lc-rs` brings its own crypto.
Any TLS in the static library must go through the run-time OpenSSL shim
(`src/openssl_runtime.rs`, which the packaging link check enforces), so a client
crate's TLS features must stay off. The reason to stay with the engine client is
not that the library cannot carry bollard's default build: it can.

The saving is real and the replacement was made to work (936 library tests, the
scripted-engine tests ported, Windows `cargo check` of the pipe code), but it
loses behaviour this layer is built to have:

- **A failed download is reported as a success on Podman 3.4.4**, the oldest
  Podman the adapter supports (API 1.40). Its error record is
  `{"progressDetail":{},"error":"..."}`, with no `errorDetail`, and bollard's
  typed download record has no `error` field, so the record is dropped. The
  live test `an_image_that_does_not_exist_fails_the_download_with_a_reason`
  fails with bollard and passes with the adapter's own client. Asking for the
  image afterwards would cost a request and lose the engine's reason.
- **Output cut right after a frame's 8-byte header looks like a clean end.**
  The stream decoder is not reachable from outside bollard. A cut anywhere else
  is caught, and a log cut in the middle of a frame is no longer an error.
- **Replies are parsed into complete models.** A `/version` component without a
  `Version`, or a create reply without `Warnings`, is an unexpected answer; the
  adapter reads only the fields it uses.
- **A line of a download that is not JSON is an error** (it was skipped), and a
  line is no longer bounded in length.
- **The engine is told by what `/version` lists**, not by its `Server` header
  (`Docker/` or `Libpod/`), which bollard does not give.
- The probe has to be sent without an API version in its path, which takes a
  request modifier over bollard's URLs, and bollard is a 0.x crate on a
  release-candidate models crate.

What bollard did keep: the pipe, socket and TCP transports, the 1.40 to 1.45
version window (the client is pinned to the agreed version), the 60-second
limits and 5 and 2-second probes, the 150-second stop, the 16 MiB output cap,
`IncompleteOutput` for a download cut in the middle of a record and for most
cuts of command output, the published port read back (IPv6 loopback included),
and the daemon id. A scripted engine still works through its custom connector.
Not run with bollard: the Windows pipe against a real engine, Docker Desktop,
and macOS.

Remote engines with TLS (`https://`, `ssh://` and non-local `tcp://`) are not
supported by this layer either way: the adapter refuses them, as the section on
addresses says, and bollard's build without TLS does not change that.

## What was run against

The engine adapter is tested against scripted engines, and against real ones
with `tests/container_runtimes_live.rs` (`#[ignore]`: it needs a runtime):

```text
cargo test -p mssql-sqlcmd --test container_runtimes_live -- --ignored --nocapture
```

- Docker Desktop and Podman on Windows, through their pipes.
- Docker on Linux, through `/var/run/docker.sock`.

Not run yet: Podman on Linux, anything on macOS, and the sockets listed for them.

## Adding a runtime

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
- **A runtime with only a command line, or an API of its own** needs a provider.
  `ContainerRuntime::sql_endpoint` lets a runtime that does not publish ports on
  this computer say where SQL Server is reached.
- Test the adapter against output captured from the real runtime, and the
  provider with `container/select.rs`'s fakes.
