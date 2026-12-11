// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Applies a connection's resolved authentication method to its
//! [`ClientContext`] (mssql-odbc T2).
//!
//! The token acquisition itself lives in mssql-tds
//! (`mssql_tds::security::azure_authentication`, behind the `azure-authentication`
//! feature). This module is the ODBC consumer: it decides which factory a
//! connection gets, builds it from the connection-string inputs in
//! `do_connect`, and registers it in `ClientContext::auth_method_map`, from
//! where mssql-tds invokes it during login when the server requests a
//! federated-authentication token.

use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
use mssql_tds::security::azure_authentication::{
    AzureTokenFactory, CredentialConfig, IntegratedTokenFactory, Secret,
};
#[cfg(windows)]
use mssql_tds::security::azure_authentication::{
    INTERACTIVE_LOGIN_TIMEOUT_SECS, InteractiveTokenFactory,
};

use crate::connection::odbc_authentication_transformer::TransformedAuth;

/// An authentication method the driver cannot honour, as the connection string
/// named it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UnsupportedAuth(pub(crate) TdsAuthenticationMethod);

/// Applies the resolved authentication to `context`: sets credentials for
/// SQL/SSPI, the pre-acquired token for `AccessToken`, or builds and registers
/// an Entra token factory for service principal / managed identity /
/// interactive / integrated. For the factory methods the credentials are
/// captured by the factory and left out of `context`, so they are never
/// serialized in LOGIN7.
///
/// `server` labels the interactive sign-in window, so it is only read on
/// Windows, the sole platform with an interactive path.
///
/// Network-free: no token is acquired here. Returns the unsupported method as
/// `Err` so the caller can surface `HYC00`.
pub(crate) fn configure_auth(
    context: &mut ClientContext,
    resolved: TransformedAuth,
    #[cfg_attr(not(windows), allow(unused_variables))] server: &str,
) -> Result<(), UnsupportedAuth> {
    // Resolve the method first and only commit it to the context on a supported
    // path, so the context is left untouched when we return `Err`.
    let method = resolved.method.clone();
    match resolved.method {
        TdsAuthenticationMethod::Password | TdsAuthenticationMethod::SSPI => {
            context.user_name = resolved.user_name;
            context.password = resolved.password;
        }
        TdsAuthenticationMethod::AccessToken => {
            context.access_token = resolved.access_token;
        }
        TdsAuthenticationMethod::ActiveDirectoryServicePrincipal => {
            let factory = AzureTokenFactory::new(CredentialConfig::ServicePrincipalSecret {
                client_id: resolved.user_name,
                secret: Secret::from(resolved.password),
            });
            context.auth_method_map.insert(
                TdsAuthenticationMethod::ActiveDirectoryServicePrincipal,
                Box::new(factory),
            );
        }
        TdsAuthenticationMethod::ActiveDirectoryManagedIdentity => {
            // A non-empty UID selects a user-assigned identity (its client id).
            let client_id = (!resolved.user_name.is_empty()).then_some(resolved.user_name);
            let factory = AzureTokenFactory::new(CredentialConfig::ManagedIdentity { client_id });
            context.auth_method_map.insert(
                TdsAuthenticationMethod::ActiveDirectoryManagedIdentity,
                Box::new(factory),
            );
        }
        #[cfg(windows)]
        TdsAuthenticationMethod::ActiveDirectoryInteractive => {
            // A non-empty UID becomes the sign-in hint and the token-cache key;
            // no secret is stored in the context.
            let login_hint = (!resolved.user_name.is_empty()).then_some(resolved.user_name);
            // Sign-in involves a human and can take minutes, far longer than the
            // default 15s login deadline. Raise the overall login timeout while
            // leaving `connect_timeout` (the per-TCP-connect cap) at its default,
            // so an unreachable server still fails fast. An app-set
            // SQL_ATTR_LOGIN_TIMEOUT (already applied to the context) wins.
            // Mirrors msodbcsql's separate login vs. connection timeouts.
            if context.login_timeout.is_none() {
                context.login_timeout = Some(INTERACTIVE_LOGIN_TIMEOUT_SECS);
            }
            let factory = InteractiveTokenFactory::new(login_hint, server.to_string());
            context.auth_method_map.insert(
                TdsAuthenticationMethod::ActiveDirectoryInteractive,
                Box::new(factory),
            );
        }
        // msodbcsql has no interactive path off Windows: `SNI_FedAuth` is not
        // compiled at all (its Makefile omits the translation unit) and the
        // dispatch site is removed by `#if !defined(XPLAT_ODBC_TODO)`
        // (`Parse.cpp:3597`). The request lands in the generic `AzureADAuth`
        // block, whose `authMode` ternary (`:3657-3660`) has no Interactive arm
        // and so resolves to `AKVCFG_AUTHMODE_INTEGRATED` — a Kerberos attempt
        // against the STS. Resolve it the same way: register the integrated
        // factory and send the integrated FedAuth workflow.
        #[cfg(not(windows))]
        TdsAuthenticationMethod::ActiveDirectoryInteractive => {
            register_integrated(context);
            context.tds_authentication_method = TdsAuthenticationMethod::ActiveDirectoryIntegrated;
            return Ok(());
        }
        TdsAuthenticationMethod::ActiveDirectoryIntegrated => register_integrated(context),
        other => return Err(UnsupportedAuth(other)),
    }
    context.tds_authentication_method = method;
    Ok(())
}

/// Registers the OS-identity token factory. The transformer has already
/// discarded any `UID`/`PWD`, so nothing identifying is stored in `context`.
fn register_integrated(context: &mut ClientContext) {
    let factory = IntegratedTokenFactory::new(context.login_timeout);
    context.auth_method_map.insert(
        TdsAuthenticationMethod::ActiveDirectoryIntegrated,
        Box::new(factory),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transformed(method: TdsAuthenticationMethod, uid: &str, pwd: &str) -> TransformedAuth {
        TransformedAuth {
            method,
            user_name: uid.to_string(),
            password: pwd.to_string(),
            access_token: None,
        }
    }

    /// Applies `resolved` against a stand-in server name; only interactive
    /// sign-in reads it (for the window title).
    fn configure(
        ctx: &mut ClientContext,
        resolved: TransformedAuth,
    ) -> Result<(), UnsupportedAuth> {
        configure_auth(ctx, resolved, "testserver.database.windows.net")
    }

    #[test]
    fn configure_auth_service_principal_hides_credentials() {
        let mut ctx = ClientContext::default();
        let r = transformed(
            TdsAuthenticationMethod::ActiveDirectoryServicePrincipal,
            "client-id",
            "top-secret",
        );
        assert!(configure(&mut ctx, r).is_ok());
        // Neither the client id nor the secret may be serialized in LOGIN7.
        assert!(ctx.user_name.is_empty());
        assert!(ctx.password.is_empty());
        assert!(
            ctx.auth_method_map
                .contains_key(&TdsAuthenticationMethod::ActiveDirectoryServicePrincipal)
        );
    }

    #[test]
    fn configure_auth_managed_identity_registers_factory() {
        let mut ctx = ClientContext::default();
        let r = transformed(
            TdsAuthenticationMethod::ActiveDirectoryManagedIdentity,
            "",
            "",
        );
        assert!(configure(&mut ctx, r).is_ok());
        assert!(ctx.user_name.is_empty());
        assert!(
            ctx.auth_method_map
                .contains_key(&TdsAuthenticationMethod::ActiveDirectoryManagedIdentity)
        );
    }

    #[test]
    fn configure_auth_password_keeps_credentials() {
        let mut ctx = ClientContext::default();
        let r = transformed(TdsAuthenticationMethod::Password, "sa", "pw");
        assert!(configure(&mut ctx, r).is_ok());
        assert_eq!(ctx.user_name, "sa");
        assert_eq!(ctx.password, "pw");
        assert!(ctx.auth_method_map.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn configure_auth_interactive_registers_factory() {
        let mut ctx = ClientContext::default();
        // UID is kept as the login hint; no secret is written to the context.
        let r = transformed(
            TdsAuthenticationMethod::ActiveDirectoryInteractive,
            "user@contoso.com",
            "",
        );
        assert!(configure(&mut ctx, r).is_ok());
        assert!(ctx.user_name.is_empty());
        assert!(ctx.password.is_empty());
        assert!(
            ctx.auth_method_map
                .contains_key(&TdsAuthenticationMethod::ActiveDirectoryInteractive)
        );
        assert_eq!(
            ctx.tds_authentication_method,
            TdsAuthenticationMethod::ActiveDirectoryInteractive
        );
        // Interactive raises the overall login deadline so a human has time to
        // sign in, while leaving the per-TCP-connect cap (`connect_timeout`) at
        // its default so an unreachable server still fails fast.
        assert_eq!(ctx.login_timeout, Some(INTERACTIVE_LOGIN_TIMEOUT_SECS));
        const { assert!(INTERACTIVE_LOGIN_TIMEOUT_SECS > 15) };
        assert_eq!(ctx.connect_timeout, 15);
    }

    #[cfg(windows)]
    #[test]
    fn configure_auth_interactive_preserves_app_login_timeout() {
        // An app-set SQL_ATTR_LOGIN_TIMEOUT (applied to the context before auth
        // config) must win over the interactive default.
        let mut ctx = ClientContext::default();
        ctx.login_timeout = Some(60);
        let r = transformed(
            TdsAuthenticationMethod::ActiveDirectoryInteractive,
            "user@contoso.com",
            "",
        );
        assert!(configure(&mut ctx, r).is_ok());
        assert_eq!(ctx.login_timeout, Some(60));
    }

    #[cfg(not(windows))]
    #[test]
    fn configure_auth_interactive_resolves_to_integrated_off_windows() {
        // msodbcsql does not compile an interactive path off Windows; the
        // request falls through its `authMode` ternary (`Parse.cpp:3657-3660`)
        // to AKVCFG_AUTHMODE_INTEGRATED, a Kerberos attempt against the STS.
        let mut ctx = ClientContext::default();
        let r = transformed(
            TdsAuthenticationMethod::ActiveDirectoryInteractive,
            "user@contoso.com",
            "",
        );
        assert!(configure(&mut ctx, r).is_ok());
        assert_eq!(
            ctx.tds_authentication_method,
            TdsAuthenticationMethod::ActiveDirectoryIntegrated,
            "LOGIN7 must carry the integrated FedAuth workflow"
        );
        assert!(
            ctx.auth_method_map
                .contains_key(&TdsAuthenticationMethod::ActiveDirectoryIntegrated)
        );
        assert!(ctx.user_name.is_empty());
        // Interactive's longer login deadline is for a human; none is involved.
        assert!(ctx.login_timeout.is_none());
    }

    #[test]
    fn configure_auth_integrated_registers_factory() {
        let mut ctx = ClientContext::default();
        let r = transformed(TdsAuthenticationMethod::ActiveDirectoryIntegrated, "", "");
        assert!(configure(&mut ctx, r).is_ok());
        assert_eq!(
            ctx.tds_authentication_method,
            TdsAuthenticationMethod::ActiveDirectoryIntegrated
        );
        assert!(
            ctx.auth_method_map
                .contains_key(&TdsAuthenticationMethod::ActiveDirectoryIntegrated)
        );
        assert!(ctx.user_name.is_empty());
        assert!(ctx.password.is_empty());
        assert!(ctx.access_token.is_none());
        assert!(ctx.login_timeout.is_none());
    }

    #[test]
    fn configure_auth_unsupported_method_is_err() {
        let mut ctx = ClientContext::default();
        let r = transformed(
            TdsAuthenticationMethod::ActiveDirectoryDeviceCodeFlow,
            "",
            "",
        );
        assert_eq!(
            configure(&mut ctx, r),
            Err(UnsupportedAuth(
                TdsAuthenticationMethod::ActiveDirectoryDeviceCodeFlow
            ))
        );
    }
}
