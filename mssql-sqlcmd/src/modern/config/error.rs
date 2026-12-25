// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::path::PathBuf;

use crate::container::ContainerError;
use crate::modern::secret::SecretError;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("unable to read or write the sqlconfig file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("the sqlconfig file {path} is not valid: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_norway::Error,
    },

    #[error("the sqlconfig file {path} must have the extension .yaml or .yml, not .{extension}")]
    UnsupportedExtension { path: PathBuf, extension: String },

    #[error("there is no current context")]
    NoCurrentContext,

    #[error("there is no context called {0:?}")]
    ContextNotFound(String),

    #[error("context {0:?} has no endpoint")]
    ContextWithoutEndpoint(String),

    #[error("the current context's endpoint does not have a container")]
    NoContainer,

    #[error("{0} must be provided")]
    MissingValue(&'static str),

    #[error("no free port was found between 1433 and 4999")]
    NoFreePort,

    #[error(transparent)]
    Secret(#[from] SecretError),

    #[error(transparent)]
    Container(#[from] ContainerError),
}
