// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The adapter family for every engine that speaks the Docker Engine API.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use super::super::error::ContainerError;
use super::super::provider::{
    AddressRefused, Candidate, Destination, Identity, Opened, Origin, RuntimeProvider,
};
use super::client;
use super::endpoint::Endpoint;
use super::info::EngineInfo;
use super::locate::{Host, SystemHost, configured, well_known};
use super::runtime::{BackgroundRuntime, EngineRuntime};
use super::transport::Transport;

/// The adapter's name in sqlconfig.
pub const PROVIDER_ID: &str = "engine";

/// The runtime names this adapter answers to. Any other engine is reached by
/// its address.
const NAMES: &[&str] = &["docker", "podman"];

/// The longest Unix socket path that connects wherever sqlcmd runs: macOS and
/// the BSDs hold 104 bytes, the terminator included, Linux 108.
const SOCKET_PATH_LIMIT: usize = 103;

pub struct EngineProvider<H: Host = SystemHost> {
    host: H,
    runtime: RefCell<Option<Rc<BackgroundRuntime>>>,
}

impl EngineProvider {
    pub fn new() -> Self {
        Self::with_host(SystemHost)
    }
}

impl Default for EngineProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl<H: Host> EngineProvider<H> {
    pub fn with_host(host: H) -> Self {
        Self {
            host,
            runtime: RefCell::new(None),
        }
    }

    /// The runtime that drives the requests, made when first needed and then
    /// shared by every engine this adapter opens.
    fn runtime(&self) -> Result<Rc<BackgroundRuntime>, ContainerError> {
        let mut slot = self.runtime.borrow_mut();
        if let Some(runtime) = slot.as_ref() {
            return Ok(Rc::clone(runtime));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|source| ContainerError::Unreachable {
                endpoint: "the engine API client".to_string(),
                source,
            })?;
        let runtime = Rc::new(BackgroundRuntime::new(runtime));
        *slot = Some(Rc::clone(&runtime));
        Ok(runtime)
    }

    fn probe(&self, endpoint: &Endpoint) -> Result<EngineInfo, ContainerError> {
        let runtime = self.runtime()?;
        let transport = self.host.transport(endpoint);
        runtime.block_on(client::probe(&*transport))
    }

    fn destination(endpoint: &Endpoint) -> Destination {
        Destination {
            provider: PROVIDER_ID.to_string(),
            address: endpoint.to_string(),
        }
    }

    /// `endpoint` as one runtime is reached however it was written: a socket
    /// by the path its links lead to, and a pipe or a host without the case
    /// it was typed in, which neither Windows nor DNS tells apart. This is what
    /// tells whether two addresses are one runtime.
    fn canonical(&self, endpoint: &Endpoint) -> Endpoint {
        match endpoint {
            Endpoint::Unix(path) => Endpoint::Unix(self.host.resolve(path)),
            Endpoint::NamedPipe(name) => Endpoint::NamedPipe(name.to_ascii_lowercase()),
            Endpoint::Tcp { host, port } => Endpoint::Tcp {
                host: host.to_ascii_lowercase(),
                port: *port,
            },
        }
    }

    /// The address to connect to and to keep for going back: the canonical one,
    /// except a socket whose resolved path is too long to connect to, when the
    /// path it was given by, a link that is shorter, is the one that works.
    fn connectable(&self, endpoint: &Endpoint) -> Endpoint {
        let canonical = self.canonical(endpoint);
        if let (Endpoint::Unix(given), Endpoint::Unix(resolved)) = (endpoint, &canonical)
            && resolved.as_os_str().len() > SOCKET_PATH_LIMIT
            && given.as_os_str().len() <= SOCKET_PATH_LIMIT
        {
            return endpoint.clone();
        }
        canonical
    }

    fn candidate(&self, endpoint: &Endpoint, origin: Origin) -> Candidate {
        Candidate {
            destination: Self::destination(endpoint),
            origin,
            state: self
                .probe(endpoint)
                .map(|info| info.identity)
                .map_err(|error| error.to_string()),
        }
    }

    /// The daemon id of each engine in `asked` that may be one that is listed
    /// at another address too: it answered as `states` say, alike. They are
    /// asked all together, under one time limit between them, and an engine
    /// that does not give one in time has none.
    fn daemon_ids(
        &self,
        asked: &[Asked],
        states: &[Result<Identity, String>],
        limit: Duration,
    ) -> Vec<Option<String>> {
        let may_have_a_twin = |index: usize| {
            states[index].as_ref().is_ok_and(|who| {
                states
                    .iter()
                    .enumerate()
                    .any(|(other, state)| other != index && state.as_ref() == Ok(who))
            })
        };
        let Ok(runtime) = self.runtime() else {
            return asked.iter().map(|_| None).collect();
        };
        let transports: Vec<Option<Box<dyn Transport>>> = (0..asked.len())
            .map(|index| {
                may_have_a_twin(index).then(|| self.host.transport(&asked[index].endpoint))
            })
            .collect();
        let mut ids: Vec<Pin<Box<dyn Future<Output = Option<String>> + '_>>> =
            Vec::with_capacity(asked.len());
        for transport in &transports {
            ids.push(match transport {
                Some(transport) => Box::pin(client::daemon_id(&**transport, limit)),
                None => Box::pin(std::future::ready(None)),
            });
        }
        runtime.block_on(all(ids))
    }

    /// Whether an engine that answered as `who` and gave `id` is one that
    /// `found` has already: it answered alike at another address and says it is
    /// the same daemon. Two daemons that answer alike, as a rootful and a
    /// rootless Podman do, are two runtimes, so an engine that does not give an
    /// id, or whose id is not the other's, is not taken for it.
    fn is_found_already(found: &Found, who: &Identity, id: Option<&str>) -> bool {
        let Some(id) = id else {
            return false;
        };
        found.engines.iter().any(|engine| {
            found.candidates[engine.candidate].state.as_ref() == Ok(who)
                && engine.id.as_deref() == Some(id)
        })
    }

    /// The candidate for a setting that points nowhere, which is still the
    /// user's choice and is reported as one.
    fn unusable_setting(source: String, reason: String) -> Candidate {
        Candidate {
            destination: Destination {
                provider: PROVIDER_ID.to_string(),
                address: source.clone(),
            },
            origin: Origin::Configured(source),
            state: Err(reason),
        }
    }

    /// Asks every engine in `asked` what it is, all at once on the one runtime,
    /// so that engines that do not answer take one time limit between them and
    /// not one each. The answers are in the order of `asked`.
    fn probe_together(&self, asked: &[Asked], limit: Duration) -> Vec<Result<Identity, String>> {
        let runtime = match self.runtime() {
            Ok(runtime) => runtime,
            Err(error) => return asked.iter().map(|_| Err(error.to_string())).collect(),
        };
        let transports: Vec<Option<Box<dyn Transport>>> = asked
            .iter()
            .map(|asked| {
                asked
                    .answer
                    .is_none()
                    .then(|| self.host.transport(&asked.endpoint))
            })
            .collect();
        let mut probes: Vec<Probe<'_>> = Vec::with_capacity(asked.len());
        for (asked, transport) in asked.iter().zip(&transports) {
            probes.push(match (&asked.answer, transport) {
                (Some(answer), _) => Box::pin(std::future::ready(answer.clone())),
                (None, Some(transport)) => Box::pin(async move {
                    client::probe_within(&**transport, limit)
                        .await
                        .map(|info| info.identity)
                        .map_err(|error| error.to_string())
                }),
                (None, None) => unreachable!("an engine that is not answered is probed"),
            });
        }
        runtime.block_on(all(probes))
    }

    /// The engines to look at, in the order they are preferred: the one the
    /// user's settings name, then the usual places. An address that was
    /// already listed, as one runtime is reached however it was written, is
    /// not listed again. `answered` is the answer already had from the engine
    /// the settings name.
    fn engines_to_ask(&self, found: &mut Found, answered: Option<&Candidate>) -> Vec<Asked> {
        let mut asked: Vec<Asked> = Vec::new();
        if let Some(setting) = configured(&self.host) {
            match setting.endpoint {
                Ok(endpoint) => self.consider(
                    found,
                    &mut asked,
                    &endpoint,
                    Origin::Configured(setting.source),
                    answered.map(|candidate| candidate.state.clone()),
                ),
                Err(reason) => found
                    .candidates
                    .push(Self::unusable_setting(setting.source, reason)),
            }
        }
        for endpoint in well_known(&self.host) {
            self.consider(found, &mut asked, &endpoint, Origin::Detected, None);
        }
        asked
    }

    /// Adds `engine` to `asked` unless its address was listed already.
    fn consider(
        &self,
        found: &mut Found,
        asked: &mut Vec<Asked>,
        engine: &Endpoint,
        origin: Origin,
        answer: Option<Result<Identity, String>>,
    ) {
        let endpoint = self.connectable(engine);
        let identity = self.canonical(engine).identity();
        if found.addresses.contains(&identity) {
            return;
        }
        found.addresses.push(identity);
        asked.push(Asked {
            endpoint,
            origin,
            answer,
        });
    }
}

/// An engine to ask what it is.
struct Asked {
    endpoint: Endpoint,
    origin: Origin,
    /// What it already said, when it was asked before.
    answer: Option<Result<Identity, String>>,
}

/// A question to an engine, on its way to an answer.
type Probe<'a> = Pin<Box<dyn Future<Output = Result<Identity, String>> + 'a>>;

/// What every one of `futures` comes to, in their order, with all of them
/// polled together.
async fn all<'a, T>(futures: Vec<Pin<Box<dyn Future<Output = T> + 'a>>>) -> Vec<T> {
    let mut running: Vec<Option<Pin<Box<dyn Future<Output = T> + 'a>>>> =
        futures.into_iter().map(Some).collect();
    let mut done: Vec<Option<T>> = running.iter().map(|_| None).collect();
    std::future::poll_fn(|context| {
        let mut waiting = false;
        for (future, output) in running.iter_mut().zip(done.iter_mut()) {
            if let Some(pending) = future {
                match pending.as_mut().poll(context) {
                    Poll::Ready(value) => {
                        *output = Some(value);
                        *future = None;
                    }
                    Poll::Pending => waiting = true,
                }
            }
        }
        if waiting {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    done.into_iter()
        .map(|output| output.expect("every future finished"))
        .collect()
}

/// What a discovery has found so far.
#[derive(Default)]
struct Found {
    candidates: Vec<Candidate>,
    /// The identities of the addresses asked.
    addresses: Vec<String>,
    /// The engines among the candidates, those that answered.
    engines: Vec<Engine>,
}

/// An engine that answered, kept to tell whether another address is the same.
struct Engine {
    /// Its place among the candidates.
    candidate: usize,
    /// The daemon id, when it gave one.
    id: Option<String>,
}

impl<H: Host> RuntimeProvider for EngineProvider<H> {
    fn id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn names(&self) -> &'static [&'static str] {
        NAMES
    }

    fn discover(&self) -> Vec<Candidate> {
        self.discover_after(None, None)
    }

    /// Looks at the engines the settings name and the usual places hold: the
    /// addresses are settled first, with no request made, then every engine
    /// that is left is asked what it is at once, then the daemon ids of those
    /// that answered alike are asked for at once, and last, in the order they
    /// were listed, the ones that answer as an engine already found at another
    /// address, and say they are the same daemon, are dropped. The first
    /// address found is the one kept, which is the user's own setting when
    /// there is one. What a runtime is is where it is, and the name and
    /// version a daemon gives only label it.
    fn discover_after(
        &self,
        configured: Option<&Candidate>,
        within: Option<Duration>,
    ) -> Vec<Candidate> {
        let limit = within.unwrap_or(client::PROBE_TIMEOUT);
        let mut found = Found::default();
        let asked = self.engines_to_ask(&mut found, configured);
        let states = self.probe_together(&asked, limit);
        let ids = self.daemon_ids(&asked, &states, limit);
        for ((asked, state), id) in asked.into_iter().zip(states).zip(ids) {
            if let Ok(who) = &state
                && Self::is_found_already(&found, who, id.as_deref())
            {
                continue;
            }
            found.engines.push(Engine {
                candidate: found.candidates.len(),
                id,
            });
            found.candidates.push(Candidate {
                destination: Self::destination(&asked.endpoint),
                origin: asked.origin,
                state,
            });
        }
        found.candidates
    }

    fn configured(&self) -> Option<Candidate> {
        let setting = configured(&self.host)?;
        Some(match setting.endpoint {
            Ok(endpoint) => self.candidate(
                &self.connectable(&endpoint),
                Origin::Configured(setting.source),
            ),
            Err(reason) => Self::unusable_setting(setting.source, reason),
        })
    }

    fn candidate_at(&self, address: &str) -> Option<Result<Candidate, AddressRefused>> {
        let address = address.trim();
        let looks_like_address =
            address.contains("://") || address.starts_with('/') || address.starts_with(r"\\");
        if !looks_like_address {
            return None;
        }
        Some(match Endpoint::parse(address) {
            Ok(endpoint) => Ok(self.candidate(
                &self.connectable(&endpoint),
                Origin::Configured("--runtime".to_string()),
            )),
            Err(error) => Err(AddressRefused(error.to_string())),
        })
    }

    fn open(&self, destination: &Destination) -> Result<Opened, ContainerError> {
        let unexpected = |detail: String| ContainerError::Unexpected {
            endpoint: destination.address.clone(),
            operation: "open",
            detail,
        };
        if destination.provider != PROVIDER_ID {
            return Err(unexpected(format!(
                "`{}` is not an engine address",
                destination.provider
            )));
        }
        let endpoint =
            Endpoint::parse(&destination.address).map_err(|error| unexpected(error.to_string()))?;
        let runtime = self.runtime()?;
        let transport = self.host.transport(&endpoint);
        let (client, info) = runtime.block_on(client::connect(transport))?;
        let engine = EngineRuntime::new(client, runtime, &info.identity);
        Ok(Opened {
            runtime: Rc::new(engine),
            identity: info.identity,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::locate::HostOs;
    use super::super::locate::tests::FakeHost;
    use super::super::testing::{Script, ScriptedTransport};
    use super::*;

    fn version_script(server: &str, body: &str) -> Script {
        Script::bytes(
            format!(
                "HTTP/1.1 200 OK\r\nServer: {server}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
    }

    fn docker() -> Script {
        version_script(
            "Docker/29.10.1 (linux)",
            r#"{"Platform":{"Name":"Docker Desktop 4.102.0"},"Version":"29.10.1","ApiVersion":"1.57","MinAPIVersion":"1.40","GitCommit":"d"}"#,
        )
    }

    fn podman() -> Script {
        version_script(
            "Libpod/5.8.11 (linux)",
            r#"{"Version":"5.8.11","ApiVersion":"1.44","MinAPIVersion":"1.24","GitCommit":"p","KernelVersion":"6.18"}"#,
        )
    }

    fn windows_with_both() -> FakeHost {
        FakeHost::new(HostOs::Windows)
            .var("USERPROFILE", "/h")
            .file("/h/.docker/config.json", r#"{"currentContext":"desktop-linux"}"#)
            .file(
                "/h/.docker/contexts/meta/fe9c6bd7/meta.json",
                r#"{"Name":"desktop-linux","Endpoints":{"docker":{"Host":"npipe:////./pipe/dockerDesktopLinuxEngine"}}}"#,
            )
            .engine("npipe:////./pipe/dockerDesktopLinuxEngine", vec![docker()])
            // Podman answers the default Docker pipe, and its own.
            .engine("npipe:////./pipe/docker_engine", vec![podman()])
            .engine("npipe:////./pipe/podman-machine-default", vec![podman()])
    }

    fn info(id: &str) -> Script {
        Script::json(200, &format!(r#"{{"ID":"{id}","Name":"host"}}"#))
    }

    /// A provider whose runtime has a paused clock, which moves on when
    /// everything waits, so that time limits cost no time.
    fn on_paused_clock(host: FakeHost) -> EngineProvider<FakeHost> {
        let provider = EngineProvider::with_host(host);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        *provider.runtime.borrow_mut() = Some(Rc::new(BackgroundRuntime::new(runtime)));
        provider
    }

    /// An engine that accepts a connection and never answers.
    fn stalled() -> Script {
        Script::bytes(b"").then_hang()
    }

    /// How much of the provider's clock `work` takes.
    fn took(provider: &EngineProvider<FakeHost>, work: impl FnOnce()) -> Duration {
        let runtime = provider.runtime().unwrap();
        let start = runtime.block_on(async { tokio::time::Instant::now() });
        work();
        runtime.block_on(async { tokio::time::Instant::now() }) - start
    }

    fn connections_to(provider: &EngineProvider<FakeHost>, pipe: &str) -> usize {
        provider
            .host
            .engines
            .borrow()
            .iter()
            .find(|(address, _)| address.contains(pipe))
            .map_or(0, |(_, transport)| transport.requests().len())
    }

    #[test]
    fn engines_that_do_not_answer_take_one_time_limit_between_them() {
        let host = FakeHost::new(HostOs::Windows)
            .var("DOCKER_HOST", "npipe:////./pipe/extra")
            .engine("npipe:////./pipe/extra", vec![stalled()])
            .engine("npipe:////./pipe/dockerDesktopLinuxEngine", vec![stalled()])
            .engine("npipe:////./pipe/docker_engine", vec![stalled()])
            .engine("npipe:////./pipe/podman-machine-default", vec![stalled()]);
        let provider = on_paused_clock(host);
        let mut found = Vec::new();
        let taken = took(&provider, || found = provider.discover());
        // Four that never answer: one limit, not four.
        assert!(
            taken >= client::PROBE_TIMEOUT && taken < client::PROBE_TIMEOUT * 2,
            "{taken:?}"
        );
        // Every one is reported, in the order it was looked for.
        assert_eq!(
            found
                .iter()
                .map(|candidate| candidate.destination.address.as_str())
                .collect::<Vec<_>>(),
            [
                "npipe:////./pipe/extra",
                "npipe:////./pipe/dockerdesktoplinuxengine",
                "npipe:////./pipe/docker_engine",
                "npipe:////./pipe/podman-machine-default"
            ]
        );
        assert!(found.iter().all(|candidate| candidate.state.is_err()));
        assert!(matches!(found[0].origin, Origin::Configured(_)));

        // A listing that only reports what else is there is given less.
        let provider = on_paused_clock(
            FakeHost::new(HostOs::Windows)
                .engine("npipe:////./pipe/docker_engine", vec![stalled()])
                .engine("npipe:////./pipe/podman-machine-default", vec![stalled()]),
        );
        let limit = Duration::from_secs(2);
        let taken = took(&provider, || {
            provider.discover_after(None, Some(limit));
        });
        assert!(taken >= limit && taken < limit * 2, "{taken:?}");
    }

    #[test]
    fn a_stalled_engine_does_not_change_what_the_others_are_found_to_be() {
        // Docker Desktop is at two addresses and says it is one daemon; a
        // third engine stalls; Podman answers. The twin is still dropped, and
        // the first address, the user's own, is the one kept.
        let host = FakeHost::new(HostOs::Windows)
            .var("DOCKER_HOST", "npipe:////./pipe/dockerDesktopLinuxEngine")
            .engine(
                "npipe:////./pipe/dockerDesktopLinuxEngine",
                vec![docker(), info("A7K2")],
            )
            .engine(
                "npipe:////./pipe/docker_engine",
                vec![docker(), info("A7K2")],
            )
            .engine("npipe:////./pipe/podman-machine-default", vec![stalled()]);
        let found = on_paused_clock(host).discover();
        assert_eq!(
            found
                .iter()
                .map(|candidate| candidate.destination.address.as_str())
                .collect::<Vec<_>>(),
            [
                "npipe:////./pipe/dockerdesktoplinuxengine",
                "npipe:////./pipe/podman-machine-default"
            ]
        );
        assert!(found[0].state.is_ok() && found[1].state.is_err());
    }

    #[test]
    fn the_engine_the_settings_name_is_not_asked_again_once_it_has_answered() {
        // No script is left for a second question to the configured engine.
        let host = FakeHost::new(HostOs::Windows)
            .var("DOCKER_HOST", "npipe:////./pipe/docker_engine")
            .engine("npipe:////./pipe/podman-machine-default", vec![podman()]);
        let provider = EngineProvider::with_host(host);
        let known = provider.configured().unwrap();
        assert!(known.state.is_err());
        let found = provider.discover_after(Some(&known), None);
        assert_eq!(found[0].state, known.state);
        assert_eq!(connections_to(&provider, "docker_engine"), 0);

        let host = FakeHost::new(HostOs::Windows)
            .var("DOCKER_HOST", "npipe:////./pipe/docker_engine")
            .engine("npipe:////./pipe/docker_engine", vec![docker()]);
        let provider = EngineProvider::with_host(host);
        let known = provider.configured().unwrap();
        assert!(known.state.is_ok());
        assert_eq!(connections_to(&provider, "docker_engine"), 1);
        let found = provider.discover_after(Some(&known), None);
        assert_eq!(found[0].state, known.state);
        assert_eq!(connections_to(&provider, "docker_engine"), 1);
    }

    /// The transport of the engine at `pipe`, to count the connections made.
    fn transport_of(provider: &EngineProvider<FakeHost>, pipe: &str) -> ScriptedTransport {
        provider
            .host
            .engines
            .borrow()
            .iter()
            .find(|(address, _)| address.contains(pipe))
            .map(|(_, transport)| transport.clone())
            .unwrap()
    }

    #[test]
    fn daemon_ids_of_engines_that_answer_alike_are_asked_for_under_one_time_limit() {
        // Three engines answer /version at once and alike, and none answers
        // /info: the wait is one limit, not one each, and none is taken for
        // another's twin.
        let stalled_info = || vec![docker(), stalled()];
        let host = FakeHost::new(HostOs::Windows)
            .var("DOCKER_HOST", "npipe:////./pipe/extra")
            .engine("npipe:////./pipe/extra", stalled_info())
            .engine("npipe:////./pipe/dockerDesktopLinuxEngine", stalled_info())
            .engine("npipe:////./pipe/docker_engine", stalled_info());
        let provider = on_paused_clock(host);
        let limit = Duration::from_secs(2);
        let mut found = Vec::new();
        let taken = took(&provider, || {
            found = provider.discover_after(None, Some(limit));
        });
        assert!(taken >= limit && taken < limit * 2, "{taken:?}");
        assert_eq!(found.iter().filter(|c| c.state.is_ok()).count(), 3);
    }

    #[test]
    fn a_short_link_to_a_socket_with_a_path_too_long_to_connect_to_is_kept_as_it_was_given() {
        let long = format!("/var/lib/{}/docker.sock", "d".repeat(120));
        let host = FakeHost::new(HostOs::Linux)
            .var("DOCKER_HOST", "unix:///run/alias.sock")
            .link("/run/alias.sock", &long)
            .link("/var/run/docker.sock", &long)
            .socket("/var/run/docker.sock")
            .engine("unix:///run/alias.sock", vec![docker()]);
        let provider = EngineProvider::with_host(host);
        // Discovery connects through the link, and the same socket at another
        // link is the same runtime, so it is listed once.
        let found = provider.discover();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].destination.address, "unix:///run/alias.sock");
        assert!(found[0].state.is_ok());

        // So does an address that is typed.
        let host = FakeHost::new(HostOs::Linux)
            .link("/run/alias.sock", &long)
            .engine("unix:///run/alias.sock", vec![docker()]);
        let candidate = EngineProvider::with_host(host)
            .candidate_at("unix:///run/alias.sock")
            .unwrap()
            .unwrap();
        assert_eq!(candidate.destination.address, "unix:///run/alias.sock");
        assert!(candidate.state.is_ok());

        // A path that is short is resolved as ever.
        let host = FakeHost::new(HostOs::Linux)
            .link("/run/alias.sock", "/var/run/docker.sock")
            .engine("unix:///var/run/docker.sock", vec![docker()]);
        let candidate = EngineProvider::with_host(host)
            .candidate_at("unix:///run/alias.sock")
            .unwrap()
            .unwrap();
        assert_eq!(candidate.destination.address, "unix:///var/run/docker.sock");
    }

    #[test]
    fn choosing_automatically_asks_the_configured_engine_once_to_choose_and_once_to_open() {
        use super::super::super::select::{RuntimeCatalog, RuntimeRequest, SelectError};

        let host = |script: fn() -> Script| {
            FakeHost::new(HostOs::Windows)
                .var("DOCKER_HOST", "npipe:////./pipe/docker_engine")
                .engine(
                    "npipe:////./pipe/docker_engine",
                    vec![script(), script(), script()],
                )
                .engine("npipe:////./pipe/podman-machine-default", vec![podman()])
        };

        // Working: asked about, then opened, and not asked again to list the
        // others, one of which is Podman.
        let provider = EngineProvider::with_host(host(docker));
        let docker_engine = transport_of(&provider, "docker_engine");
        let catalog = RuntimeCatalog::new(vec![Box::new(provider)]);
        let selected = catalog.select(&RuntimeRequest::Auto).ok().unwrap();
        assert_eq!(selected.identity.name, "docker");
        assert_eq!(selected.others.len(), 1);
        assert_eq!(selected.others[0].identity.name, "podman");
        assert_eq!(docker_engine.requests().len(), 2);

        // Down: asked once, and the others are still listed.
        let down = || Script::json(500, r#"{"message":"engine is stopped"}"#);
        let provider = EngineProvider::with_host(host(down));
        let docker_engine = transport_of(&provider, "docker_engine");
        let catalog = RuntimeCatalog::new(vec![Box::new(provider)]);
        let Err(SelectError::ConfiguredUnreachable { alternatives, .. }) =
            catalog.select(&RuntimeRequest::Auto)
        else {
            panic!("expected the configured engine to be reported");
        };
        assert_eq!(alternatives.len(), 1);
        assert_eq!(docker_engine.requests().len(), 1);
    }

    /// The addresses found, in order.
    fn addresses(provider: &EngineProvider<FakeHost>) -> Vec<String> {
        provider
            .discover()
            .iter()
            .map(|candidate| candidate.destination.address.clone())
            .collect()
    }

    #[test]
    fn two_addresses_of_one_docker_desktop_are_one_runtime() {
        // Docker Desktop answers its own pipe and the default Docker pipe
        // alike, and says it is the same daemon at both.
        let host = FakeHost::new(HostOs::Windows)
            .var("DOCKER_HOST", "npipe:////./pipe/dockerDesktopLinuxEngine")
            .engine(
                "npipe:////./pipe/dockerDesktopLinuxEngine",
                vec![docker(), info("A7K2:JKMV")],
            )
            .engine(
                "npipe:////./pipe/docker_engine",
                vec![docker(), info("A7K2:JKMV")],
            )
            .engine("npipe:////./pipe/podman-machine-default", vec![podman()]);
        let provider = EngineProvider::with_host(host);
        let found = provider.discover();
        // The one the user's setting names is kept, and Podman is another.
        assert_eq!(
            found
                .iter()
                .map(|candidate| candidate.destination.address.as_str())
                .collect::<Vec<_>>(),
            [
                "npipe:////./pipe/dockerdesktoplinuxengine",
                "npipe:////./pipe/podman-machine-default"
            ]
        );
        assert!(matches!(found[0].origin, Origin::Configured(_)));
    }

    #[test]
    fn engines_that_answer_alike_with_other_ids_or_none_are_different_runtimes() {
        let different = FakeHost::new(HostOs::Windows)
            .engine(
                "npipe:////./pipe/dockerDesktopLinuxEngine",
                vec![docker(), info("AAAA")],
            )
            .engine(
                "npipe:////./pipe/docker_engine",
                vec![docker(), info("BBBB")],
            );
        assert_eq!(
            addresses(&EngineProvider::with_host(different)),
            [
                "npipe:////./pipe/dockerdesktoplinuxengine",
                "npipe:////./pipe/docker_engine",
                "npipe:////./pipe/podman-machine-default"
            ]
        );

        // A daemon that does not say which it is is not taken for another.
        let silent = FakeHost::new(HostOs::Windows)
            .engine(
                "npipe:////./pipe/dockerDesktopLinuxEngine",
                vec![docker(), info("AAAA")],
            )
            .engine("npipe:////./pipe/docker_engine", vec![docker()]);
        assert_eq!(addresses(&EngineProvider::with_host(silent)).len(), 3);

        // A rootful and a rootless Podman, which answer alike, with the ids
        // of their own.
        let podmans = FakeHost::new(HostOs::Windows)
            .engine(
                "npipe:////./pipe/docker_engine",
                vec![podman(), info("1111")],
            )
            .engine(
                "npipe:////./pipe/podman-machine-default",
                vec![podman(), info("2222")],
            );
        let found = EngineProvider::with_host(podmans).discover();
        let podmans: Vec<_> = found
            .iter()
            .filter(|candidate| candidate.state.is_ok())
            .collect();
        assert_eq!(podmans.len(), 2);
    }

    #[test]
    fn docker_and_podman_running_together_are_told_apart_by_what_answers() {
        let provider = EngineProvider::with_host(windows_with_both());
        let found = provider.discover();
        let summary: Vec<(String, String, bool)> = found
            .iter()
            .map(|candidate| {
                (
                    candidate.destination.address.clone(),
                    candidate.state.as_ref().unwrap().name.clone(),
                    matches!(candidate.origin, Origin::Configured(_)),
                )
            })
            .collect();
        // The context's pipe is also on the well-known list and is listed
        // once. The Podman machine answers the default Docker pipe and its
        // own: two addresses, two runtimes that say they are the same.
        assert_eq!(
            summary,
            [
                (
                    "npipe:////./pipe/dockerdesktoplinuxengine".to_string(),
                    "docker".to_string(),
                    true
                ),
                (
                    "npipe:////./pipe/docker_engine".to_string(),
                    "podman".to_string(),
                    false
                ),
                (
                    "npipe:////./pipe/podman-machine-default".to_string(),
                    "podman".to_string(),
                    false
                ),
            ]
        );
        assert_eq!(
            found[0].origin,
            Origin::Configured("the Docker context desktop-linux".into())
        );
    }

    #[test]
    fn daemons_that_answer_alike_at_different_sockets_are_different_runtimes() {
        // A rootful and a rootless Podman report the same version and commit.
        let host = FakeHost::new(HostOs::Linux)
            .var("XDG_RUNTIME_DIR", "/run/user/1000")
            .socket("/run/podman/podman.sock")
            .socket("/run/user/1000/podman/podman.sock")
            .engine("unix:///run/podman/podman.sock", vec![podman()])
            .engine("unix:///run/user/1000/podman/podman.sock", vec![podman()]);
        let found = EngineProvider::with_host(host).discover();
        // (Paths are joined with the separator of the machine the test runs on.)
        let addresses: Vec<String> = found
            .iter()
            .map(|candidate| candidate.destination.address.replace('\\', "/"))
            .collect();
        assert_eq!(
            addresses,
            [
                "unix:///run/user/1000/podman/podman.sock",
                "unix:///run/podman/podman.sock"
            ]
        );
        assert!(found.iter().all(|c| c.state.is_ok()));
    }

    #[test]
    fn one_address_reached_two_ways_is_one_runtime_at_its_resolved_address() {
        // /var/run is a link to /run, and DOCKER_HOST names the link.
        let host = FakeHost::new(HostOs::Linux)
            .var("DOCKER_HOST", "unix:///var/run/docker.sock")
            .socket("/var/run/docker.sock")
            .link("/var/run/docker.sock", "/run/docker.sock")
            .engine("unix:///run/docker.sock", vec![docker()]);
        let found = EngineProvider::with_host(host).discover();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].destination.address, "unix:///run/docker.sock");
        assert_eq!(found[0].origin, Origin::Configured("DOCKER_HOST".into()));

        // Windows does not tell the pipe's spellings apart.
        let host = FakeHost::new(HostOs::Windows)
            .var("DOCKER_HOST", "npipe:////./pipe/Docker_Engine")
            .engine("npipe:////./pipe/Docker_Engine", vec![docker()]);
        let found = EngineProvider::with_host(host).discover();
        let at_docker_engine = found
            .iter()
            .filter(|c| {
                c.destination
                    .address
                    .to_lowercase()
                    .ends_with("docker_engine")
            })
            .count();
        assert_eq!(at_docker_engine, 1);
    }

    #[test]
    fn an_address_the_user_types_is_canonical_too() {
        let host = FakeHost::new(HostOs::Linux)
            .link("/var/run/docker.sock", "/run/docker.sock")
            .engine("unix:///run/docker.sock", vec![docker()]);
        let candidate = EngineProvider::with_host(host)
            .candidate_at("/var/run/docker.sock")
            .unwrap()
            .unwrap();
        assert_eq!(candidate.destination.address, "unix:///run/docker.sock");
        assert!(candidate.state.is_ok());
    }

    #[test]
    fn an_address_nothing_answers_at_is_a_candidate_that_cannot_be_used() {
        let provider = EngineProvider::with_host(FakeHost::new(HostOs::Windows));
        let found = provider.discover();
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|candidate| candidate.state.is_err()));
        assert!(
            found[0]
                .state
                .as_ref()
                .unwrap_err()
                .contains("dockerdesktoplinuxengine")
        );
    }

    #[test]
    fn spellings_of_one_pipe_or_host_select_one_destination() {
        let host = FakeHost::new(HostOs::Windows)
            .engine("npipe:////./pipe/docker_engine", vec![docker(), docker()])
            .engine("tcp://localhost:2375", vec![docker(), docker()]);
        let provider = EngineProvider::with_host(host);
        let at = |address: &str| provider.candidate_at(address).unwrap().unwrap().destination;
        assert_eq!(
            at("npipe:////./pipe/Docker_Engine"),
            at("npipe:////./pipe/docker_engine")
        );
        assert_eq!(at("tcp://LOCALHOST:2375"), at("tcp://localhost:2375"));
    }

    #[test]
    fn a_docker_host_that_is_wrong_is_a_candidate_that_says_so() {
        let host = FakeHost::new(HostOs::Linux).var("DOCKER_HOST", "ssh://me@elsewhere");
        let found = EngineProvider::with_host(host).discover();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].origin, Origin::Configured("DOCKER_HOST".into()));
        assert!(found[0].state.as_ref().unwrap_err().contains("ssh"));
    }

    #[test]
    fn an_address_the_user_types_is_probed() {
        let host = FakeHost::new(HostOs::Linux).engine("unix:///p.sock", vec![podman()]);
        let provider = EngineProvider::with_host(host);
        let candidate = provider.candidate_at("unix:///p.sock").unwrap().unwrap();
        assert_eq!(candidate.state.unwrap().name, "podman");
        assert_eq!(candidate.destination.provider, "engine");

        // Words are names, not addresses, and an address that is no good is
        // refused rather than passed over.
        assert!(provider.candidate_at("podman").is_none());
        let refused = provider
            .candidate_at("tcp://10.0.0.5:2375")
            .unwrap()
            .unwrap_err();
        assert!(refused.0.contains("not on this computer"));
    }

    #[test]
    fn opening_connects_and_names_the_runtime_by_what_it_is() {
        let host = FakeHost::new(HostOs::Linux).engine("unix:///p.sock", vec![podman()]);
        let provider = EngineProvider::with_host(host);
        let opened = provider
            .open(&Destination {
                provider: "engine".into(),
                address: "unix:///p.sock".into(),
            })
            .unwrap();
        assert_eq!(opened.identity.name, "podman");
        assert_eq!(opened.runtime.tool(), "podman");
    }

    #[test]
    fn opening_fails_plainly_when_nothing_answers_or_the_destination_is_foreign() {
        let provider = EngineProvider::with_host(FakeHost::new(HostOs::Linux));
        let nothing = provider.open(&Destination {
            provider: "engine".into(),
            address: "unix:///gone.sock".into(),
        });
        assert!(matches!(nothing, Err(ContainerError::Unreachable { .. })));

        let foreign = provider.open(&Destination {
            provider: "wslc".into(),
            address: "x".into(),
        });
        assert!(matches!(foreign, Err(ContainerError::Unexpected { .. })));

        let broken = provider.open(&Destination {
            provider: "engine".into(),
            address: "garbage".into(),
        });
        assert!(matches!(broken, Err(ContainerError::Unexpected { .. })));
    }
}
