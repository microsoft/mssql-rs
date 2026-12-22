// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The Docker Engine API as a runtime adapter.
//!
//! One implementation drives every engine that speaks the API, which is what
//! makes Docker, Podman and engines not yet written work alike. What a user
//! points sqlcmd at is an address, found from the settings Docker's own tools
//! read ([`locate`]) or given; what answers there says what it is.

pub mod api;
pub mod client;
pub mod endpoint;
pub mod http;
pub mod info;
pub mod locate;
pub mod provider;
pub mod runtime;
pub mod stream;
pub mod transport;
pub mod version;

#[cfg(test)]
mod testing;

pub use endpoint::{Endpoint, EndpointError};
pub use provider::EngineProvider;
pub use runtime::EngineRuntime;
