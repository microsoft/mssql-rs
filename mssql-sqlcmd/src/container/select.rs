// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Choosing the runtime a command uses, from what the user asked and what is
//! on the computer.
//!
//! The rules, which hold for every provider:
//!
//! - An address the user gives is used as it is.
//! - A name picks the runtime that says it is that, wherever it is found.
//! - With nothing asked, what the user already configured is the choice when it
//!   works, and nothing else can decide it: the others are looked at only so
//!   that they can be reported, after it is opened and with less time to
//!   answer. Failing that, the first runtime found, in a fixed order of
//!   preference.
//! - A runtime that cannot be reached is never replaced by another one in
//!   silence: the user is told, and told which others are there.

use std::fmt;
use std::rc::Rc;
use std::str::FromStr;
use std::time::Duration;

use super::engine::EngineProvider;
use super::error::ContainerError;
use super::provider::{Candidate, Destination, Identity, Origin, RuntimeProvider};
use super::runtime::ContainerRuntime;

/// The order runtimes are preferred in when the user has not chosen and none
/// is configured. A runtime not named here comes after these.
const PREFERENCE: &[&str] = &["docker", "podman", "wslc", "apple-containers"];

/// How long each runtime is given to say what it is when it is only being
/// listed, as one that is not the choice: it feeds a hint, and a runtime that
/// stalls should not hold the command up for long.
const LISTING_TIMEOUT: Duration = Duration::from_secs(2);

/// What the user asked for with `--runtime`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RuntimeRequest {
    /// Find one.
    #[default]
    Auto,
    /// The runtime that says it is this: `docker`, `podman`, ...
    Name(String),
    /// The runtime at this address.
    Address(String),
}

/// A `--runtime` with nothing in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("give a runtime name, an address, or `auto`")]
pub struct RequestError;

impl FromStr for RuntimeRequest {
    type Err = RequestError;

    fn from_str(text: &str) -> Result<Self, RequestError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(RequestError);
        }
        if text.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if text.contains("://") || text.starts_with('/') || text.starts_with(r"\\") {
            return Ok(Self::Address(text.to_string()));
        }
        Ok(Self::Name(text.to_ascii_lowercase()))
    }
}

impl fmt::Display for RuntimeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Name(text) | Self::Address(text) => f.write_str(text),
        }
    }
}

/// A runtime that could have been used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub identity: Identity,
    pub destination: Destination,
}

/// The runtime chosen, opened.
pub struct Selected {
    pub runtime: Rc<dyn ContainerRuntime>,
    pub identity: Identity,
    pub destination: Destination,
    /// How it was found.
    pub origin: Origin,
    /// The other runtimes that could have been used.
    pub others: Vec<Found>,
}

/// Why no runtime was chosen.
#[derive(Debug)]
pub enum SelectError {
    /// The name is not one any provider answers to.
    UnknownName { name: String, known: Vec<String> },
    /// The address cannot be used.
    BadAddress { address: String, reason: String },
    /// The address was given, and nothing usable is there.
    AddressUnreachable { address: String, reason: String },
    /// No runtime was found, or none that says it is `wanted`.
    NotFound {
        wanted: Option<String>,
        found: Vec<Found>,
    },
    /// The runtime the user's settings name cannot be used.
    ConfiguredUnreachable {
        source: String,
        address: String,
        reason: String,
        alternatives: Vec<Found>,
    },
    /// The runtime a container was made with cannot be reached.
    SavedUnreachable {
        destination: Destination,
        /// Boxed, as the error would make this type large to return.
        error: Box<ContainerError>,
    },
    /// A container was made through a provider this sqlcmd does not have.
    UnknownProvider(String),
    /// The runtime was found but could not be opened.
    Open(ContainerError),
}

pub struct RuntimeCatalog {
    providers: Vec<Box<dyn RuntimeProvider>>,
}

impl RuntimeCatalog {
    pub fn new(providers: Vec<Box<dyn RuntimeProvider>>) -> Self {
        Self { providers }
    }

    /// The providers sqlcmd has. A runtime with an adapter of its own is added
    /// here.
    pub fn standard() -> Self {
        Self::new(vec![Box::new(EngineProvider::new())])
    }

    /// The runtime names the providers answer to.
    pub fn names(&self) -> Vec<String> {
        self.providers
            .iter()
            .flat_map(|provider| provider.names())
            .map(|name| (*name).to_string())
            .collect()
    }

    /// Chooses the runtime a new container is made in.
    pub fn select(&self, request: &RuntimeRequest) -> Result<Selected, SelectError> {
        match request {
            RuntimeRequest::Address(address) => self.select_address(address),
            RuntimeRequest::Name(name) => {
                let known = self.names();
                if !known.iter().any(|candidate| candidate == name) {
                    return Err(SelectError::UnknownName {
                        name: name.clone(),
                        known,
                    });
                }
                self.select_named(name, self.discover())
            }
            RuntimeRequest::Auto => self.select_auto(),
        }
    }

    /// Opens the runtime a container was made in, and no other.
    pub fn reopen(&self, destination: &Destination) -> Result<Selected, SelectError> {
        let provider = self.provider(&destination.provider)?;
        let opened = provider
            .open(destination)
            .map_err(|error| SelectError::SavedUnreachable {
                destination: destination.clone(),
                error: Box::new(error),
            })?;
        Ok(Selected {
            runtime: opened.runtime,
            identity: opened.identity,
            destination: destination.clone(),
            origin: Origin::Configured("sqlconfig".to_string()),
            others: Vec::new(),
        })
    }

    fn provider(&self, id: &str) -> Result<&dyn RuntimeProvider, SelectError> {
        self.providers
            .iter()
            .find(|provider| provider.id() == id)
            .map(Box::as_ref)
            .ok_or_else(|| SelectError::UnknownProvider(id.to_string()))
    }

    fn discover(&self) -> Vec<Candidate> {
        self.providers
            .iter()
            .flat_map(|provider| provider.discover())
            .collect()
    }

    fn select_address(&self, address: &str) -> Result<Selected, SelectError> {
        for provider in &self.providers {
            match provider.candidate_at(address) {
                None => continue,
                Some(Err(refused)) => {
                    return Err(SelectError::BadAddress {
                        address: address.to_string(),
                        reason: refused.0,
                    });
                }
                Some(Ok(candidate)) => {
                    return match &candidate.state {
                        Ok(_) => self.open(&candidate, Vec::new()),
                        Err(reason) => Err(SelectError::AddressUnreachable {
                            address: address.to_string(),
                            reason: reason.clone(),
                        }),
                    };
                }
            }
        }
        Err(SelectError::BadAddress {
            address: address.to_string(),
            reason: "no container runtime sqlcmd knows is reached at an address like it"
                .to_string(),
        })
    }

    fn select_named(
        &self,
        name: &str,
        candidates: Vec<Candidate>,
    ) -> Result<Selected, SelectError> {
        let chosen = usable(&candidates).find(|(_, identity)| identity.name == name);
        match chosen {
            Some((candidate, _)) => self.open(candidate, others(&candidates, candidate)),
            None => Err(SelectError::NotFound {
                wanted: Some(name.to_string()),
                found: usable(&candidates).map(|(c, i)| found(c, i)).collect(),
            }),
        }
    }

    /// What the user's own settings name is the choice, and is asked about
    /// once, then opened first. The others are looked for after it, and only
    /// to be told about, so that whatever they are cannot decide it; they are
    /// given less time to answer than a runtime that may be used. When the
    /// runtime the settings name is down it is not replaced, and the others are
    /// listed in the error.
    fn select_auto(&self) -> Result<Selected, SelectError> {
        let configured = self
            .providers
            .iter()
            .enumerate()
            .find_map(|(index, provider)| {
                provider.configured().map(|candidate| (index, candidate))
            });
        let Some((owner, configured)) = configured else {
            return self.select_automatically(self.discover());
        };
        if configured.state.is_ok() {
            let mut selected = self.open(&configured, Vec::new())?;
            selected.others = others(&self.list_after(owner, &configured), &configured);
            return Ok(selected);
        }
        self.select_automatically(self.list_after(owner, &configured))
    }

    /// Every runtime there is, to tell the user about, given the answer already
    /// had from the one the settings name, which is `owner`'s.
    fn list_after(&self, owner: usize, configured: &Candidate) -> Vec<Candidate> {
        self.providers
            .iter()
            .enumerate()
            .flat_map(|(index, provider)| {
                provider.discover_after(
                    (index == owner).then_some(configured),
                    Some(LISTING_TIMEOUT),
                )
            })
            .collect()
    }

    fn select_automatically(&self, candidates: Vec<Candidate>) -> Result<Selected, SelectError> {
        // What the user's own settings name is the choice, working or not.
        if let Some(configured) = candidates
            .iter()
            .find(|candidate| matches!(candidate.origin, Origin::Configured(_)))
        {
            return match &configured.state {
                Ok(_) => self.open(configured, others(&candidates, configured)),
                Err(reason) => Err(SelectError::ConfiguredUnreachable {
                    source: match &configured.origin {
                        Origin::Configured(source) => source.clone(),
                        Origin::Detected => String::new(),
                    },
                    address: configured.destination.address.clone(),
                    reason: reason.clone(),
                    alternatives: usable(&candidates).map(|(c, i)| found(c, i)).collect(),
                }),
            };
        }
        let mut ranked: Vec<(&Candidate, &Identity)> = usable(&candidates).collect();
        ranked.sort_by_key(|(_, identity)| rank(&identity.name));
        match ranked.first() {
            Some((candidate, _)) => self.open(candidate, others(&candidates, candidate)),
            None => Err(SelectError::NotFound {
                wanted: None,
                found: Vec::new(),
            }),
        }
    }

    fn open(&self, candidate: &Candidate, others: Vec<Found>) -> Result<Selected, SelectError> {
        let provider = self.provider(&candidate.destination.provider)?;
        let opened = provider
            .open(&candidate.destination)
            .map_err(SelectError::Open)?;
        Ok(Selected {
            runtime: opened.runtime,
            identity: opened.identity,
            destination: candidate.destination.clone(),
            origin: candidate.origin.clone(),
            others,
        })
    }
}

/// The candidates that answered, with who they are.
fn usable(candidates: &[Candidate]) -> impl Iterator<Item = (&Candidate, &Identity)> {
    candidates
        .iter()
        .filter_map(|candidate| candidate.state.as_ref().ok().map(|i| (candidate, i)))
}

fn found(candidate: &Candidate, identity: &Identity) -> Found {
    Found {
        identity: identity.clone(),
        destination: candidate.destination.clone(),
    }
}

/// The usable candidates other than `chosen`.
fn others(candidates: &[Candidate], chosen: &Candidate) -> Vec<Found> {
    usable(candidates)
        .filter(|(candidate, _)| candidate.destination != chosen.destination)
        .map(|(candidate, identity)| found(candidate, identity))
        .collect()
}

fn rank(name: &str) -> usize {
    PREFERENCE
        .iter()
        .position(|preferred| *preferred == name)
        .unwrap_or(PREFERENCE.len())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::container::provider::{AddressRefused, Opened};
    use crate::container::{
        ContainerId, ContainerState, EnvVar, ExecOutput, LogWait, Platform, RunSpec,
    };

    /// A runtime that does nothing; the tests are about which one is chosen.
    struct Idle(&'static str);

    impl ContainerRuntime for Idle {
        fn tool(&self) -> &str {
            self.0
        }
        fn pull(
            &self,
            _: &str,
            _: Option<&Platform>,
            _: &mut dyn FnMut(&str),
        ) -> Result<(), ContainerError> {
            Ok(())
        }
        fn create(&self, _: &RunSpec) -> Result<ContainerId, ContainerError> {
            ContainerId::new("x")
        }
        fn start(&self, _: &ContainerId) -> Result<(), ContainerError> {
            Ok(())
        }
        fn stop(&self, _: &ContainerId) -> Result<(), ContainerError> {
            Ok(())
        }
        fn remove(&self, _: &ContainerId) -> Result<(), ContainerError> {
            Ok(())
        }
        fn inspect(&self, _: &ContainerId) -> Result<Option<ContainerState>, ContainerError> {
            Ok(None)
        }
        fn wait_for_log(
            &self,
            _: &ContainerId,
            _: &str,
            _: Option<std::time::Duration>,
        ) -> Result<LogWait, ContainerError> {
            Ok(LogWait::Found)
        }
        fn exec_with_env_within(
            &self,
            _: &ContainerId,
            _: &[EnvVar],
            _: &[&str],
            _: std::time::Duration,
        ) -> Result<ExecOutput, ContainerError> {
            Ok(ExecOutput::default())
        }
    }

    struct FakeProvider {
        id: &'static str,
        names: &'static [&'static str],
        candidates: Vec<Candidate>,
        address: Option<Result<Candidate, AddressRefused>>,
        opened: RefCell<Vec<String>>,
        /// How many times every runtime was looked for.
        discoveries: Rc<std::cell::Cell<usize>>,
        /// How many times the runtime the settings name was asked about.
        configured_asked: Rc<std::cell::Cell<usize>>,
        /// How many listings were given that answer, so as not to ask again.
        reused: Rc<std::cell::Cell<usize>>,
        /// The time the last listing gave each runtime.
        within: Rc<std::cell::Cell<Option<Duration>>>,
    }

    impl FakeProvider {
        fn new(
            id: &'static str,
            names: &'static [&'static str],
            candidates: Vec<Candidate>,
        ) -> Self {
            Self {
                id,
                names,
                candidates,
                address: None,
                opened: RefCell::default(),
                discoveries: Rc::default(),
                configured_asked: Rc::default(),
                reused: Rc::default(),
                within: Rc::default(),
            }
        }
    }

    impl RuntimeProvider for FakeProvider {
        fn id(&self) -> &'static str {
            self.id
        }
        fn names(&self) -> &'static [&'static str] {
            self.names
        }
        fn discover(&self) -> Vec<Candidate> {
            self.discoveries.set(self.discoveries.get() + 1);
            self.candidates.clone()
        }
        fn discover_after(
            &self,
            configured: Option<&Candidate>,
            within: Option<Duration>,
        ) -> Vec<Candidate> {
            self.reused
                .set(self.reused.get() + usize::from(configured.is_some()));
            self.within.set(within);
            self.discover()
        }
        fn configured(&self) -> Option<Candidate> {
            self.configured_asked.set(self.configured_asked.get() + 1);
            self.candidates
                .iter()
                .find(|candidate| matches!(candidate.origin, Origin::Configured(_)))
                .cloned()
        }
        fn candidate_at(&self, _: &str) -> Option<Result<Candidate, AddressRefused>> {
            self.address.clone()
        }
        fn open(&self, destination: &Destination) -> Result<Opened, ContainerError> {
            self.opened.borrow_mut().push(destination.address.clone());
            let name = self
                .candidates
                .iter()
                .chain(self.address.iter().flatten())
                .find(|c| c.destination == *destination)
                .and_then(|c| c.state.clone().ok())
                .unwrap_or(Identity {
                    name: "saved".into(),
                    display: "Saved".into(),
                });
            Ok(Opened {
                runtime: Rc::new(Idle("tool")),
                identity: name,
            })
        }
    }

    fn candidate(provider: &str, address: &str, name: &str, origin: Origin) -> Candidate {
        Candidate {
            destination: Destination {
                provider: provider.into(),
                address: address.into(),
            },
            origin,
            state: Ok(Identity {
                name: name.into(),
                display: name.to_uppercase(),
            }),
        }
    }

    fn down(provider: &str, address: &str, origin: Origin) -> Candidate {
        Candidate {
            destination: Destination {
                provider: provider.into(),
                address: address.into(),
            },
            origin,
            state: Err("nothing answers".into()),
        }
    }

    fn catalog(candidates: Vec<Candidate>) -> RuntimeCatalog {
        RuntimeCatalog::new(vec![Box::new(FakeProvider::new(
            "engine",
            &["docker", "podman"],
            candidates,
        ))])
    }

    fn chosen(result: Result<Selected, SelectError>) -> String {
        result.expect("a runtime is chosen").destination.address
    }

    #[test]
    fn requests_are_read_from_what_the_user_typed() {
        let read = |text: &str| text.parse::<RuntimeRequest>().unwrap();
        assert_eq!(read("auto"), RuntimeRequest::Auto);
        assert_eq!(read("AUTO"), RuntimeRequest::Auto);
        assert_eq!(read("Podman"), RuntimeRequest::Name("podman".into()));
        assert_eq!(read("wslc"), RuntimeRequest::Name("wslc".into()));
        for address in [
            "npipe:////./pipe/x",
            "unix:///run/x.sock",
            "/run/x.sock",
            r"\\.\pipe\x",
            "tcp://127.0.0.1:2375",
        ] {
            assert_eq!(
                read(address),
                RuntimeRequest::Address(address.into()),
                "{address}"
            );
        }
        assert_eq!("  ".parse::<RuntimeRequest>(), Err(RequestError));
        assert_eq!(RuntimeRequest::default().to_string(), "auto");
    }

    #[test]
    fn with_nothing_asked_the_users_own_setting_is_the_choice_and_the_others_are_only_reported() {
        let provider = FakeProvider::new(
            "engine",
            &["docker", "podman"],
            vec![
                candidate("engine", "pipe-podman", "podman", Origin::Detected),
                candidate(
                    "engine",
                    "pipe-docker",
                    "docker",
                    Origin::Configured("DOCKER_HOST".into()),
                ),
            ],
        );
        let discoveries = Rc::clone(&provider.discoveries);
        let catalog = RuntimeCatalog::new(vec![Box::new(provider)]);
        let selected = catalog.select(&RuntimeRequest::Auto).ok().unwrap();
        // The configured one is the choice, opened before anything else is
        // looked for; the others are found after it only to be told about.
        assert_eq!(selected.destination.address, "pipe-docker");
        assert_eq!(selected.origin, Origin::Configured("DOCKER_HOST".into()));
        assert_eq!(discoveries.get(), 1);
        assert_eq!(selected.others.len(), 1);
        assert_eq!(selected.others[0].identity.name, "podman");
    }

    #[test]
    fn the_runtime_the_settings_name_is_asked_about_once_when_it_works_and_when_it_is_down() {
        for working in [true, false] {
            let origin = Origin::Configured("DOCKER_HOST".into());
            let configured = if working {
                candidate("engine", "pipe-docker", "docker", origin)
            } else {
                down("engine", "pipe-docker", origin)
            };
            let provider = FakeProvider::new(
                "engine",
                &["docker", "podman"],
                vec![
                    configured,
                    candidate("engine", "pipe-podman", "podman", Origin::Detected),
                ],
            );
            let asked = Rc::clone(&provider.configured_asked);
            let reused = Rc::clone(&provider.reused);
            let within = Rc::clone(&provider.within);
            let catalog = RuntimeCatalog::new(vec![Box::new(provider)]);
            let result = catalog.select(&RuntimeRequest::Auto);
            assert_eq!(result.is_ok(), working);
            // Asked once, and the listing was given the answer; it gives the
            // others the shorter time.
            assert_eq!(asked.get(), 1, "working: {working}");
            assert_eq!(reused.get(), 1, "working: {working}");
            assert_eq!(within.get(), Some(LISTING_TIMEOUT), "working: {working}");
        }
    }

    #[test]
    fn a_configured_runtime_that_is_down_is_not_replaced_in_silence() {
        let catalog = catalog(vec![
            down(
                "engine",
                "pipe-docker",
                Origin::Configured("the Docker context desktop-linux".into()),
            ),
            candidate("engine", "pipe-podman", "podman", Origin::Detected),
        ]);
        let Err(SelectError::ConfiguredUnreachable {
            source,
            address,
            alternatives,
            ..
        }) = catalog.select(&RuntimeRequest::Auto)
        else {
            panic!("expected the configured runtime to be reported");
        };
        assert_eq!(source, "the Docker context desktop-linux");
        assert_eq!(address, "pipe-docker");
        assert_eq!(alternatives[0].identity.name, "podman");
    }

    #[test]
    fn without_a_setting_the_first_runtime_in_the_order_of_preference_is_used() {
        let catalog = catalog(vec![
            candidate("engine", "a-podman", "podman", Origin::Detected),
            candidate("engine", "b-other", "moby-lite", Origin::Detected),
            candidate("engine", "c-docker", "docker", Origin::Detected),
        ]);
        let selected = catalog.select(&RuntimeRequest::Auto).ok().unwrap();
        assert_eq!(selected.destination.address, "c-docker");
        // The ones passed over are reported, in the order they were found.
        let others: Vec<_> = selected
            .others
            .iter()
            .map(|o| o.identity.name.as_str())
            .collect();
        assert_eq!(others, ["podman", "moby-lite"]);
    }

    #[test]
    fn a_runtime_that_is_down_is_not_a_candidate_unless_it_is_configured() {
        let catalog = catalog(vec![
            down("engine", "a-docker", Origin::Detected),
            candidate("engine", "b-podman", "podman", Origin::Detected),
        ]);
        assert_eq!(chosen(catalog.select(&RuntimeRequest::Auto)), "b-podman");
    }

    #[test]
    fn nothing_found_says_so() {
        let catalog = catalog(vec![down("engine", "a", Origin::Detected)]);
        assert!(matches!(
            catalog.select(&RuntimeRequest::Auto),
            Err(SelectError::NotFound { wanted: None, .. })
        ));
    }

    #[test]
    fn a_name_picks_the_runtime_that_says_it_is_that_wherever_it_was_found() {
        let catalog = catalog(vec![
            candidate("engine", "default-pipe", "podman", Origin::Detected),
            candidate(
                "engine",
                "desktop-pipe",
                "docker",
                Origin::Configured("the Docker context x".into()),
            ),
        ]);
        assert_eq!(
            chosen(catalog.select(&RuntimeRequest::Name("podman".into()))),
            "default-pipe"
        );
        assert_eq!(
            chosen(catalog.select(&RuntimeRequest::Name("docker".into()))),
            "desktop-pipe"
        );
    }

    #[test]
    fn a_name_that_nothing_running_answers_to_lists_what_is_there() {
        let catalog = catalog(vec![candidate("engine", "p", "podman", Origin::Detected)]);
        let Err(SelectError::NotFound { wanted, found }) =
            catalog.select(&RuntimeRequest::Name("docker".into()))
        else {
            panic!("expected not found");
        };
        assert_eq!(wanted.as_deref(), Some("docker"));
        assert_eq!(found[0].identity.name, "podman");
    }

    #[test]
    fn a_name_no_provider_answers_to_is_unknown() {
        let catalog = catalog(Vec::new());
        let Err(SelectError::UnknownName { name, known }) =
            catalog.select(&RuntimeRequest::Name("wslc".into()))
        else {
            panic!("expected an unknown name");
        };
        assert_eq!(name, "wslc");
        assert_eq!(known, ["docker", "podman"]);
    }

    #[test]
    fn an_address_is_used_as_given_or_refused_for_a_reason() {
        let mut provider = FakeProvider::new("engine", &["docker"], Vec::new());
        provider.address = Some(Ok(candidate(
            "engine",
            "unix:///x.sock",
            "moby-lite",
            Origin::Detected,
        )));
        let catalog = RuntimeCatalog::new(vec![Box::new(provider)]);
        assert_eq!(
            chosen(catalog.select(&RuntimeRequest::Address("unix:///x.sock".into()))),
            "unix:///x.sock"
        );

        let mut provider = FakeProvider::new("engine", &["docker"], Vec::new());
        provider.address = Some(Err(AddressRefused("not on this computer".into())));
        let catalog = RuntimeCatalog::new(vec![Box::new(provider)]);
        assert!(matches!(
            catalog.select(&RuntimeRequest::Address("tcp://10.0.0.1:1".into())),
            Err(SelectError::BadAddress { .. })
        ));

        let mut provider = FakeProvider::new("engine", &["docker"], Vec::new());
        provider.address = Some(Ok(down("engine", "unix:///gone.sock", Origin::Detected)));
        let catalog = RuntimeCatalog::new(vec![Box::new(provider)]);
        assert!(matches!(
            catalog.select(&RuntimeRequest::Address("unix:///gone.sock".into())),
            Err(SelectError::AddressUnreachable { .. })
        ));

        // No provider deals in such an address.
        let catalog = catalog_without_addresses();
        assert!(matches!(
            catalog.select(&RuntimeRequest::Address("whatever://x".into())),
            Err(SelectError::BadAddress { .. })
        ));
    }

    fn catalog_without_addresses() -> RuntimeCatalog {
        catalog(Vec::new())
    }

    #[test]
    fn a_saved_destination_is_reopened_through_its_own_provider_without_looking_around() {
        let provider = FakeProvider::new(
            "engine",
            &["docker"],
            vec![candidate("engine", "other", "podman", Origin::Detected)],
        );
        let catalog = RuntimeCatalog::new(vec![Box::new(provider)]);
        let saved = Destination {
            provider: "engine".into(),
            address: "saved-pipe".into(),
        };
        let selected = catalog.reopen(&saved).ok().unwrap();
        assert_eq!(selected.destination, saved);
        assert!(selected.others.is_empty());

        let foreign = Destination {
            provider: "wslc".into(),
            address: "x".into(),
        };
        assert!(matches!(
            catalog.reopen(&foreign),
            Err(SelectError::UnknownProvider(_))
        ));
    }

    #[test]
    fn providers_that_answer_to_other_names_are_all_known() {
        let catalog = RuntimeCatalog::new(vec![
            Box::new(FakeProvider::new(
                "engine",
                &["docker", "podman"],
                Vec::new(),
            )),
            Box::new(FakeProvider::new("wslc", &["wslc"], Vec::new())),
        ]);
        assert_eq!(catalog.names(), ["docker", "podman", "wslc"]);
    }
}
