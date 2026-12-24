// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Security module: integrated authentication plus Always Encrypted crypto.
//!
//! Integrated authentication: abstractions and implementations for SSPI
//! (Windows) and GSSAPI (Linux/macOS) authentication with SQL Server.
//!
//! Always Encrypted: the client-side crypto infrastructure — platform-native
//! crypto primitives (`crypto`), the AEAD cell cipher and parameter encryption
//! (`encryption`), `sp_describe_parameter_encryption` parsing
//! (`describe_parameter_encryption`), the cell-decryptor seam
//! (`cell_decryptor`), and the column master key store providers (`keystore`).
//! Results of `sp_describe_parameter_encryption` are cached per connection by
//! the query-metadata cache (`query_metadata_cache`).
//!
//! # Platform Support
//!
//! - **Windows**: SSPI with Negotiate, Kerberos, and NTLM packages
//! - **Linux/macOS**: GSSAPI with Kerberos only
//!
//! # Feature Flags
//!
//! - `sspi`: Enables Windows SSPI support
//! - `gssapi`: Enables Unix GSSAPI/Kerberos support
//! - `azure-authentication`: Compiles `azure_authentication`, ready-made Azure
//!   authentication token factories. Off by default.

pub(crate) mod cell_decryptor;
pub(crate) mod crypto;
// Internal cross-crate consumers must use the same approved platform providers.
/// Internal native-binding support, not a semver-stable application API.
#[doc(hidden)]
pub use crypto::{fill_random, hmac_sha256};
pub(crate) mod describe_parameter_encryption;
pub(crate) mod encryption;
mod error;
mod identity;
pub(crate) mod keystore;
pub mod mock;
pub(crate) mod query_metadata_cache;
mod security_context;
mod spn;

// Re-export public types
pub use error::SecurityError;
pub use identity::{IntegratedIdentity, current_integrated_identity, current_thread_impersonates};
pub use security_context::{
    IntegratedAuthConfig, Negotiation, SecurityContext, SecurityContextProvider, SecurityPackage,
    SspiAuthToken,
};
pub use spn::{canonicalize_hostname, is_loopback_address, make_spn, make_spn_canonicalized};

// Always Encrypted key store provider API.
pub use keystore::{ColumnEncryptionKeyStoreProvider, RsaKeyStoreProvider};

// Platform-specific implementations
#[cfg(windows)]
pub mod windows;

#[cfg(unix)]
pub mod unix;

#[cfg(feature = "azure-authentication")]
pub mod azure_authentication;

// Re-export platform implementations
#[cfg(windows)]
pub use windows::WindowsSspiContext;

#[cfg(unix)]
pub use unix::GssapiContext;

/// Creates a platform-appropriate security context.
///
/// On Windows, creates a `WindowsSspiContext`.
/// On Unix, creates a `GssapiContext`.
///
/// # Arguments
///
/// * `config` - Configuration for integrated authentication
/// * `server` - The server hostname (FQDN preferred)
/// * `port` - The server port
///
/// # Errors
///
/// Returns `SecurityError` if the security context cannot be created.
#[cfg(windows)]
pub fn create_security_context(
    config: &IntegratedAuthConfig,
    server: &str,
    port: u16,
) -> Result<Box<dyn SecurityContext>, SecurityError> {
    Ok(Box::new(windows::WindowsSspiContext::new(
        config, server, port,
    )?))
}

/// Creates a platform-specific security context for integrated authentication.
#[cfg(unix)]
pub fn create_security_context(
    config: &IntegratedAuthConfig,
    server: &str,
    port: u16,
) -> Result<Box<dyn SecurityContext>, SecurityError> {
    Ok(Box::new(unix::GssapiContext::new(config, server, port)?))
}

#[cfg(not(any(windows, unix)))]
pub fn create_security_context(
    _config: &IntegratedAuthConfig,
    _server: &str,
    _port: u16,
) -> Result<Box<dyn SecurityContext>, SecurityError> {
    Err(SecurityError::NotSupported(
        "Integrated authentication is only supported on Windows and Unix platforms".to_string(),
    ))
}

/// Creates a GSSAPI context that logs in with `initiator`'s own credentials,
/// from the credential cache it names, whatever the default cache is by then.
/// Creation fails if that cache no longer holds the principal's tickets, rather
/// than authenticating as someone else, so a caller that chose the identity
/// beforehand (such as a connection pool keyed by it) can rely on it.
///
/// # Errors
///
/// Returns `SecurityError` if the context cannot be created or the identity's
/// credentials cannot be acquired. On Windows, `SecurityError::NotSupported`:
/// SSPI logs in as the calling thread's identity, which the caller must check.
#[cfg(unix)]
pub fn create_bound_security_context(
    config: &IntegratedAuthConfig,
    initiator: &IntegratedIdentity,
    server: &str,
    port: u16,
) -> Result<Box<dyn SecurityContext>, SecurityError> {
    Ok(Box::new(unix::GssapiContext::bound(
        config, initiator, server, port,
    )?))
}

/// See the Unix form: SSPI cannot be given another identity's credentials.
#[cfg(not(unix))]
pub fn create_bound_security_context(
    _config: &IntegratedAuthConfig,
    _initiator: &IntegratedIdentity,
    _server: &str,
    _port: u16,
) -> Result<Box<dyn SecurityContext>, SecurityError> {
    Err(SecurityError::NotSupported(
        "A login bound to a Kerberos identity's credentials requires GSSAPI".to_string(),
    ))
}
