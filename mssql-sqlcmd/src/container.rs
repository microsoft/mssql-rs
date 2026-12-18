// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Container tools sqlcmd creates SQL Server containers with.
//!
//! [`ContainerRuntime`] is what the commands need from a tool. [`CliRuntime`]
//! implements it by running the tool's command line; Docker is the first tool
//! and the others it can drive (Podman, nerdctl, ...) differ in flags, not in
//! shape. [`registry`] lists the tags of an image without a tool.

pub mod cli;
pub mod error;
pub mod process;
pub mod registry;
pub mod runtime;

pub use cli::CliRuntime;
pub use error::ContainerError;
pub use runtime::{
    ContainerId, ContainerRuntime, ContainerState, EnvVar, ExecOutput, LogWait, Platform,
    PortBinding, RunSpec, RuntimeKind,
};
