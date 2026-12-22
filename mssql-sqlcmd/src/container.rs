// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Container runtimes sqlcmd creates SQL Server containers in.
//!
//! [`ContainerRuntime`] is what the commands need from a runtime. A
//! [`RuntimeProvider`] finds the runtimes of one kind and opens them, and the
//! [`RuntimeCatalog`] chooses among the providers' runtimes from what the user
//! asked and what is on the computer. [`engine`] is the provider for every
//! runtime that speaks the Docker Engine API, Docker and Podman among them;
//! [`CliRuntime`] drives a runtime through its command line, for those that
//! have no such API. [`registry`] lists the tags of an image without a runtime.

pub mod cli;
// The engine API client runs on tokio, which only 64-bit builds have, as the
// modern commands that use it do.
#[cfg(target_pointer_width = "64")]
pub mod engine;
pub mod error;
pub mod process;
pub mod provider;
pub mod registry;
pub mod runtime;
#[cfg(target_pointer_width = "64")]
pub mod select;

pub use cli::CliRuntime;
pub use error::{ContainerError, OutputFault};
pub use provider::{Candidate, Destination, Identity, Opened, Origin, RuntimeProvider};
pub use runtime::{
    ContainerId, ContainerRuntime, ContainerState, EnvVar, ExecOutput, LogWait, Platform,
    PortBinding, RunSpec, RuntimeKind, SqlEndpoint,
};
#[cfg(target_pointer_width = "64")]
pub use select::{Found, RuntimeCatalog, RuntimeRequest, SelectError, Selected};
