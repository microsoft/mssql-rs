// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The adapter family for every engine that speaks the Docker Engine API.

use std::cell::RefCell;
use std::rc::Rc;

use super::super::error::ContainerError;
use super::super::provider::{
    AddressRefused, Candidate, Destination, Identity, Opened, Origin, RuntimeProvider,
};
use super::client;
use super::endpoint::Endpoint;
use super::info::EngineInfo;
use super::locate::{Host, SystemHost, configured, well_known};
use super::runtime::{BackgroundRuntime, EngineRuntime};

/// The adapter's name in sqlconfig.
pub const PROVIDER_ID: &str = "engine";

/// The runtime names this adapter answers to. Any other engine is reached by
/// its address.
const NAMES: &[&str] = &["docker", "podman"];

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
    /// it was typed in, which neither Windows nor DNS tells apart.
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

    /// The daemon id of the engine at `endpoint`, if it gives one.
    fn daemon_id(&self, endpoint: &Endpoint) -> Option<String> {
        let runtime = self.runtime().ok()?;
        let transport = self.host.transport(endpoint);
        runtime.block_on(client::daemon_id(&*transport))
    }

    /// Whether the engine at `endpoint`, which answered as `who`, is one that
    /// `found` has already: it answered alike at another address and says it is
    /// the same daemon. Two daemons that answer alike, as a rootful and a
    /// rootless Podman do, are two runtimes, so an engine that does not give an
    /// id, or whose id is not the other's, is not taken for it.
    fn is_found_already(&self, found: &mut Found, endpoint: &Endpoint, who: &Identity) -> bool {
        let twins: Vec<usize> = found
            .engines
            .iter()
            .enumerate()
            .filter(|(_, engine)| found.candidates[engine.candidate].state.as_ref() == Ok(who))
            .map(|(index, _)| index)
            .collect();
        if twins.is_empty() {
            return false;
        }
        let Some(id) = self.daemon_id(endpoint) else {
            return false;
        };
        twins.into_iter().any(|twin| {
            let known = &mut found.engines[twin];
            let other = known
                .id
                .get_or_insert_with(|| self.daemon_id(&known.endpoint));
            other.as_deref() == Some(id.as_str())
        })
    }

    /// Asks the engine at `endpoint` what it is and adds it to `found`, unless
    /// an engine was already asked at the same address, or answers as the same
    /// daemon as one already found at another: the first address found is the
    /// one kept, which is the user's own setting when there is one. What a
    /// runtime is is where it is, and the name and version a daemon gives only
    /// label it.
    fn add(&self, found: &mut Found, endpoint: &Endpoint, origin: Origin) {
        let endpoint = self.canonical(endpoint);
        let identity = endpoint.identity();
        if found.addresses.contains(&identity) {
            return;
        }
        found.addresses.push(identity);
        let candidate = self.candidate(&endpoint, origin);
        if let Ok(who) = &candidate.state
            && self.is_found_already(found, &endpoint, who)
        {
            return;
        }
        found.engines.push(Engine {
            candidate: found.candidates.len(),
            endpoint,
            id: None,
        });
        found.candidates.push(candidate);
    }
    /// Adds what the user's settings name, if they name anything, to `found`.
    fn add_configured(&self, found: &mut Found) {
        let Some(setting) = configured(&self.host) else {
            return;
        };
        match setting.endpoint {
            Ok(endpoint) => self.add(found, &endpoint, Origin::Configured(setting.source)),
            // A setting that points nowhere is still the user's choice, and
            // is reported as one.
            Err(reason) => found.candidates.push(Candidate {
                destination: Destination {
                    provider: PROVIDER_ID.to_string(),
                    address: setting.source.clone(),
                },
                origin: Origin::Configured(setting.source),
                state: Err(reason),
            }),
        }
    }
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
    endpoint: Endpoint,
    /// The daemon id, once asked: `Some(None)` is an engine that gave none.
    id: Option<Option<String>>,
}

impl<H: Host> RuntimeProvider for EngineProvider<H> {
    fn id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn names(&self) -> &'static [&'static str] {
        NAMES
    }

    fn discover(&self) -> Vec<Candidate> {
        let mut found = Found::default();
        self.add_configured(&mut found);
        for endpoint in well_known(&self.host) {
            self.add(&mut found, &endpoint, Origin::Detected);
        }
        found.candidates
    }

    fn configured(&self) -> Option<Candidate> {
        let mut found = Found::default();
        self.add_configured(&mut found);
        found.candidates.pop()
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
                &self.canonical(&endpoint),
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
    use super::super::testing::Script;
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
