// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The sqlconfig file: the endpoints, users and contexts the modern commands
//! share. Its format is go-sqlcmd's.

pub mod contexts;
pub mod error;
pub mod file;
pub mod model;

pub use contexts::{CurrentContext, NewContainerContext};
pub use error::ConfigError;
pub use file::ConfigFile;
pub use model::{RuntimeDetails, SqlConfig};
