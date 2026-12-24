// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::method::Method;

/// Why a token could not be acquired.
#[derive(Debug, thiserror::Error)]
pub enum EntraError {
    /// The method needs a client id, which `-U` or the environment gives.
    #[error("Must provide 'client id[@tenant id]' as the user name when using {}", .0.name())]
    MissingClientId(Method),

    /// The method needs a tenant id, which go-sqlcmd would have taken from the
    /// server and sqlcmd has no way to know before it connects.
    #[error(
        "Must provide the tenant id as 'client id@tenant id' in the user name, or set {variable}, when using {}",
        .method.name()
    )]
    MissingTenantId {
        method: Method,
        variable: &'static str,
    },

    /// The method needs a secret that was not given.
    #[error("Must provide {what} when using {}", .method.name())]
    MissingSecret { method: Method, what: &'static str },

    /// An environment variable the method needs is not set.
    #[error("Must set the environment variable {variable} when using {}", .method.name())]
    MissingVariable {
        method: Method,
        variable: &'static str,
    },

    /// The environment names a way to sign in that this module cannot use.
    #[error("{what} is not supported yet")]
    Unsupported { what: &'static str },

    /// The Azure SDK could not make the credential or could not get the token.
    #[error("{0}")]
    Credential(String),

    /// No token came within the time limit.
    #[error("No access token was received within {0} seconds")]
    TimedOut(u64),

    /// The runtime the request runs on could not be started.
    #[error("Unable to start the token request: {0}")]
    Runtime(String),
}
