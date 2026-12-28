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
