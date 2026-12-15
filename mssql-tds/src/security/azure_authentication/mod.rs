// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Ready-made Microsoft Entra ID token callbacks for
//! [`EntraIdTokenFactory`](crate::connection::client_context::EntraIdTokenFactory).
//!
//! `mssql-tds` calls a factory registered in
//! [`ClientContext::auth_method_map`](crate::connection::client_context::ClientContext::auth_method_map)
//! when the server asks for a federated-authentication token during login. This
//! module supplies factories for the methods msodbcsql supports, so every
//! consumer acquires tokens the same way:
//!
//! | Factory | Method | Platforms |
//! |---|---|---|
//! | [`AzureTokenFactory`] with [`CredentialConfig::ServicePrincipalSecret`] | `ActiveDirectoryServicePrincipal` | all |
//! | [`AzureTokenFactory`] with [`CredentialConfig::ManagedIdentity`] | `ActiveDirectoryManagedIdentity` | all |
//! | [`IntegratedTokenFactory`] | `ActiveDirectoryIntegrated` | Windows (OneAuth through `mssql-auth.dll`, which must be present in System32); Linux and macOS (Kerberos to ADFS WS-Trust) |
//! | `InteractiveTokenFactory` | `ActiveDirectoryInteractive` | Windows only (also needs `mssql-auth.dll`) |
//!
//! # Enabling
//!
//! The module and its dependencies (the Azure SDK, `reqwest`, and on Windows
//! extra `windows` bindings) are compiled only when the `azure-authentication`
//! Cargo feature is on. It is not a default feature:
//!
//! ```toml
//! mssql-tds = { version = "0.6", features = ["azure-authentication"] }
//! ```
//!
//! Enabling the feature compiles the factories and nothing more. `mssql-tds`
//! never registers one on its own, and constructing one starts no
//! authentication: a token is requested only when a login that uses the factory
//! reaches the point where the server asks for it. The consumer chooses the
//! method, resolves its own settings (connection-string keywords, attribute
//! precedence, error reporting) and registers the factory for each connection:
//!
//! ```rust,no_run
//! use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
//! use mssql_tds::security::azure_authentication::{
//!     AzureTokenFactory, CredentialConfig, Secret,
//! };
//!
//! let mut context = ClientContext::default();
//! let factory = AzureTokenFactory::new(CredentialConfig::ServicePrincipalSecret {
//!     client_id: "00000000-0000-0000-0000-000000000000".to_string(),
//!     secret: Secret::from("client-secret".to_string()),
//! });
//! context.auth_method_map.insert(
//!     TdsAuthenticationMethod::ActiveDirectoryServicePrincipal,
//!     Box::new(factory),
//! );
//! context.tds_authentication_method = TdsAuthenticationMethod::ActiveDirectoryServicePrincipal;
//! ```
//!
//! A consumer that needs something else keeps implementing
//! [`EntraIdTokenFactory`](crate::connection::client_context::EntraIdTokenFactory)
//! itself; the two approaches register the same way.
//!
//! # Behavior
//!
//! - There is no default credential chain: each factory uses exactly the
//!   identity it was constructed for.
//! - Service-principal and managed-identity credentials are cached
//!   process-wide by identity, so concurrent connections share one credential
//!   and its token cache. The integrated factory caches nothing, matching
//!   msodbcsql; the interactive factory reuses OneAuth's per-account context.
//! - On Windows, the integrated and interactive factories load `mssql-auth.dll`
//!   (OneAuth), the library the Microsoft ODBC Driver for SQL Server uses, from
//!   System32 only. `mssql-tds` does not ship or install it. If it is missing,
//!   the first login that needs a token fails with
//!   [`SecurityError::LoadLibraryFailed`](crate::security::SecurityError::LoadLibraryFailed).
//!   Linux and macOS do not need it.
//! - The integrated and interactive factories (and the Kerberos flow behind
//!   integrated authentication off Windows) present msodbcsql's Entra
//!   application id and redirect URI, with no way for the caller to choose
//!   another. Tenants therefore see every consumer as the Microsoft ODBC Driver
//!   for SQL Server in sign-in logs, and conditional-access policies match it
//!   as that application. The service-principal and managed-identity factories
//!   authenticate as the identity they were given and are unaffected.
//! - The service-principal secret is sent to the authority the server names in
//!   FEDAUTHINFO, which must be `https`. On a connection whose certificate is
//!   not validated, a hostile server could redirect it; prefer strict or
//!   validated encryption for service-principal authentication.
//! - No token, secret or authorization header is logged. Do not enable
//!   trace-level logging for the `azure_*` crates in production: the
//!   service-principal secret travels in their token-request body.

mod credential;
#[cfg(any(not(windows), test))]
mod federated;
mod integrated;
#[cfg(windows)]
mod interactive;
#[cfg(windows)]
mod msqa;

pub use credential::{AzureTokenFactory, CredentialConfig};
pub use integrated::IntegratedTokenFactory;
#[cfg(windows)]
pub use interactive::{
    InteractiveTokenFactory, LOGIN_TIMEOUT_SECS as INTERACTIVE_LOGIN_TIMEOUT_SECS,
};

/// A client secret held by [`CredentialConfig::ServicePrincipalSecret`],
/// redacted in `Debug` output. Re-exported so callers need no direct
/// `azure_core` dependency.
pub use azure_core::credentials::Secret;

use crate::core::TdsResult;
use crate::error::Error;
use url::{Position, Url};

/// Normalizes an SPN/resource into a v2 scope by ensuring a single `/.default`
/// suffix (e.g. `https://database.windows.net/` becomes
/// `https://database.windows.net/.default`).
pub(crate) fn normalize_scope(spn: &str) -> String {
    let trimmed = spn.trim_end_matches('/');
    if trimmed.ends_with("/.default") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/.default")
    }
}

/// Splits an STS URL such as `https://login.microsoftonline.com/<tenant>` into
/// its authority (`https://login.microsoftonline.com`) and tenant.
///
/// Requires `https` — the client secret is sent to this authority, so an
/// unencrypted endpoint is rejected. The host is not otherwise restricted:
/// matching msodbcsql (via `azure-identity-cpp`) and the Azure SDK, the
/// server-provided authority is trusted. See the module-level note on the
/// residual risk when the TDS channel is not certificate-validated.
///
/// Parsing goes through the `url` crate (WHATWG): the scheme and host are
/// lowercased and the default `:443` port is dropped.
pub(crate) fn split_sts_url(sts_url: &str) -> TdsResult<(String, String)> {
    // The URL is server-provided (FEDAUTHINFO): tolerate surrounding whitespace.
    let url = Url::parse(sts_url.trim())
        .map_err(|e| Error::ConnectionError(format!("invalid STS URL: {sts_url} ({e})")))?;
    if url.scheme() != "https" {
        return Err(Error::ConnectionError(format!(
            "STS URL must use https: {sts_url}"
        )));
    }
    let authority = url[..Position::BeforePath].to_string();
    let tenant = url
        .path_segments()
        .and_then(|mut segments| segments.next())
        .filter(|segment| !segment.is_empty())
        .ok_or_else(|| Error::ConnectionError(format!("STS URL is missing a tenant: {sts_url}")))?
        .to_string();
    Ok((authority, tenant))
}

/// Encodes a string as UTF-16LE bytes — the token format the FedAuth token
/// message carries on the wire.
pub(crate) fn encode_utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_appends_default_suffix() {
        assert_eq!(
            normalize_scope("https://database.windows.net/"),
            "https://database.windows.net/.default"
        );
        assert_eq!(
            normalize_scope("https://database.windows.net"),
            "https://database.windows.net/.default"
        );
    }

    #[test]
    fn scope_preserves_existing_default() {
        assert_eq!(
            normalize_scope("https://database.windows.net/.default"),
            "https://database.windows.net/.default"
        );
    }

    #[test]
    fn sts_url_microsoftonline_authority_and_tenant() {
        let (authority, tenant) =
            split_sts_url("https://login.microsoftonline.com/72f988bf-1234").unwrap();
        assert_eq!(authority, "https://login.microsoftonline.com");
        assert_eq!(tenant, "72f988bf-1234");
    }

    #[test]
    fn sts_url_windows_net_authority_and_tenant() {
        let (authority, tenant) = split_sts_url("https://login.windows.net/common/oauth2").unwrap();
        assert_eq!(authority, "https://login.windows.net");
        assert_eq!(tenant, "common");
    }

    #[test]
    fn sts_url_trailing_slash_ok() {
        let (authority, tenant) = split_sts_url("https://login.windows.net/my-tenant/").unwrap();
        assert_eq!(authority, "https://login.windows.net");
        assert_eq!(tenant, "my-tenant");
    }

    #[test]
    fn sts_url_missing_tenant_is_error() {
        assert!(split_sts_url("https://login.microsoftonline.com").is_err());
    }

    #[test]
    fn sts_url_missing_scheme_is_error() {
        assert!(split_sts_url("login.microsoftonline.com/tenant").is_err());
    }

    #[test]
    fn sts_url_rejects_non_https() {
        assert!(split_sts_url("http://login.microsoftonline.com/tenant").is_err());
    }

    #[test]
    fn sts_url_accepts_any_https_authority() {
        // Matches msodbcsql / the Azure SDK: the server-provided authority is
        // trusted as long as it is https (see the module security note). This
        // covers sovereign clouds and any other Entra-compatible endpoint.
        assert!(split_sts_url("https://login.microsoftonline.us/tenant").is_ok());
        assert!(split_sts_url("https://login.partner.microsoftonline.cn/tenant").is_ok());
        assert!(split_sts_url("https://sts.contoso.example/tenant").is_ok());
    }

    #[test]
    fn sts_url_default_https_port_normalized() {
        // WHATWG drops the default :443 port; harmless since 443 is the https
        // default. Non-default ports are preserved (see next test).
        let (authority, tenant) =
            split_sts_url("https://login.microsoftonline.com:443/my-tenant").unwrap();
        assert_eq!(authority, "https://login.microsoftonline.com");
        assert_eq!(tenant, "my-tenant");
    }

    #[test]
    fn sts_url_non_default_port_preserved() {
        let (authority, tenant) =
            split_sts_url("https://sts.contoso.example:8443/my-tenant").unwrap();
        assert_eq!(authority, "https://sts.contoso.example:8443");
        assert_eq!(tenant, "my-tenant");
    }

    #[test]
    fn sts_url_scheme_is_case_insensitive() {
        // URL schemes are case-insensitive; the reconstructed authority is
        // normalized to lowercase https.
        let (authority, tenant) =
            split_sts_url("HTTPS://login.microsoftonline.com/my-tenant").unwrap();
        assert_eq!(authority, "https://login.microsoftonline.com");
        assert_eq!(tenant, "my-tenant");
    }

    #[test]
    fn sts_url_trims_surrounding_whitespace() {
        let (authority, tenant) = split_sts_url("  https://login.windows.net/my-tenant  ").unwrap();
        assert_eq!(authority, "https://login.windows.net");
        assert_eq!(tenant, "my-tenant");
    }

    #[test]
    fn utf16le_encoding_is_little_endian() {
        // 'A' = U+0041 -> 0x41 0x00; 'AB' -> 0x41 0x00 0x42 0x00
        assert_eq!(encode_utf16le("A"), vec![0x41, 0x00]);
        assert_eq!(encode_utf16le("AB"), vec![0x41, 0x00, 0x42, 0x00]);
    }
}
