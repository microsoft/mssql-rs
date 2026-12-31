// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The seam a new container runtime plugs into.
//!
//! A [`RuntimeProvider`] is an adapter family: it knows how to find the
//! runtimes it drives on this computer and how to open one as a
//! [`ContainerRuntime`]. The Docker Engine API is the first
//! ([`engine::EngineProvider`](super::engine::EngineProvider)), and covers
//! Docker, Podman and every engine that speaks the same API. A runtime with an
//! API or a command line of its own gets a provider of its own, registered in
//! [`RuntimeCatalog`](super::RuntimeCatalog); nothing that uses a runtime
//! changes.

use super::error::ContainerError;
use super::runtime::ContainerRuntime;
use std::rc::Rc;
use std::time::Duration;

/// What a runtime says it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The name a user gives `--runtime`: `docker`, `podman`, `wslc`, ...
    pub name: String,
    /// What messages call it: `Docker Desktop 4.102.0 (247973)`.
    pub display: String,
}

/// Where a runtime is, and the adapter that drives it. sqlconfig keeps one
/// with each container so that every later command goes where the first did.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Destination {
    /// The adapter: [`RuntimeProvider::id`].
    pub provider: String,
    /// What the adapter needs to reach the runtime. For the engine adapter it
    /// is an address such as `npipe:////./pipe/docker_engine`.
    pub address: String,
}

/// How a runtime came to be a candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The user's own settings name it, such as `DOCKER_HOST` or the current
    /// Docker context. The text says which.
    Configured(String),
    /// It was found by looking where runtimes usually are.
    Detected,
}

/// A runtime that may be used, and whether it can be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub destination: Destination,
    pub origin: Origin,
    /// Who answered, or why nobody could.
    pub state: Result<Identity, String>,
}

/// A runtime that was opened, with what it is.
pub struct Opened {
    pub runtime: Rc<dyn ContainerRuntime>,
    pub identity: Identity,
}

/// An address the user typed, that a provider understands but cannot use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressRefused(pub String);

pub trait RuntimeProvider {
    /// The adapter's name in sqlconfig.
    fn id(&self) -> &'static str;

    /// The runtime names a user may give for what this adapter drives.
    fn names(&self) -> &'static [&'static str];

    /// The runtimes this adapter can find without being told where, the ones
    /// the user's settings name first, each already asked what it is.
    fn discover(&self) -> Vec<Candidate>;

    /// The runtime the user's own settings name, asked what it is, without
    /// looking for any other. `None` when the settings name none, or the
    /// adapter has no settings.
    fn configured(&self) -> Option<Candidate> {
        None
    }

    /// [`discover`](Self::discover), given what [`configured`](Self::configured)
    /// returned, which is not asked again: the user's own runtime is asked what
    /// it is once. `within` is how long each runtime is given to answer, when
    /// it is not the adapter's usual: for a listing that only reports what else
    /// is there, which a slow runtime should not hold up. An adapter that does
    /// not know how to reuse the answer discovers as usual.
    fn discover_after(
        &self,
        configured: Option<&Candidate>,
        within: Option<Duration>,
    ) -> Vec<Candidate> {
        let _ = (configured, within);
        self.discover()
    }

    /// A candidate for an address the user typed. `None` when this adapter
    /// does not deal in addresses of that kind.
    fn candidate_at(&self, address: &str) -> Option<Result<Candidate, AddressRefused>>;

    /// Connects to the runtime at `destination`.
    fn open(&self, destination: &Destination) -> Result<Opened, ContainerError>;
}
