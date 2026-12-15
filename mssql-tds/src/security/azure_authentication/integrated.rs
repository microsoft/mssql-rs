// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `Authentication=ActiveDirectoryIntegrated` — an Entra token for the
//! operating-system identity, with no prompt and no secret in the connection
//! string.
//!
//! The mechanism differs by platform, as it does in msodbcsql:
//!
//! - **Windows** asks `mssql-auth.dll` (OneAuth) to sign in as the logged-on
//!   Windows account (`msqa::acquire_integrated_token`), the path
//!   `SNISecMSQAGetAccessToken` takes for `MSQAAuthMethod::ActiveDirectoryIntegrated`.
//! - **Linux and macOS** authenticate to the tenant's ADFS with the Kerberos
//!   ticket from `kinit` and exchange the resulting SAML assertion for a token
//!   (`federated`), the `AzureADAuth` path msodbcsql compiles there.
//!
//! No token is cached: every connection acquires afresh, as msodbcsql does.

use async_trait::async_trait;

use crate::connection::client_context::{EntraIdTokenFactory, TdsAuthenticationMethod};
use crate::core::TdsResult;

#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::connection::client_context::DEFAULT_CONNECT_TIMEOUT_SECS;
#[cfg(windows)]
use crate::error::Error;
#[cfg(windows)]
use crate::security::SecurityError;
#[cfg(windows)]
use tracing::debug;

/// msodbcsql's Entra application id and redirect URI for the MSQA path
/// (`Parse.cpp:3606-3608`).
#[cfg(windows)]
const PUBLIC_CLIENT_ID: &str = "2c1229aa-16c5-4ff5-b46b-4f7fe2a2a9c8";
#[cfg(windows)]
const REDIRECT_URI: &str = "https://sqlaad/";

/// Acquires access tokens for the operating-system identity.
///
/// Registering it does not authenticate: a token is requested only when the
/// server asks for one during login.
#[derive(Clone)]
pub struct IntegratedTokenFactory {
    /// How long transient OneAuth failures are retried. msodbcsql retries
    /// while the login timeout has not elapsed (`Parse.cpp:3641-3647`).
    #[cfg(windows)]
    retry_budget: Duration,
}

impl IntegratedTokenFactory {
    /// `login_timeout_secs` bounds transient retries on Windows. An unset or
    /// zero (unlimited) login timeout falls back to the default connect
    /// timeout so a persistently "transient" failure cannot retry forever.
    #[cfg_attr(not(windows), expect(unused_variables))]
    pub fn new(login_timeout_secs: Option<u32>) -> Self {
        Self {
            #[cfg(windows)]
            retry_budget: Duration::from_secs(u64::from(
                login_timeout_secs
                    .filter(|&secs| secs > 0)
                    .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS),
            )),
        }
    }

    #[cfg(windows)]
    async fn acquire(&self, spn: String, sts_url: String) -> TdsResult<String> {
        let started = Instant::now();
        let mut wait = Duration::from_millis(100);
        loop {
            let (sts, resource) = (sts_url.clone(), spn.clone());
            let attempt = tokio::task::spawn_blocking(crate::trace_context::propagate(move || {
                super::msqa::acquire_integrated_token(
                    &sts,
                    &resource,
                    PUBLIC_CLIENT_ID,
                    REDIRECT_URI,
                )
            }))
            .await
            .map_err(|e| {
                Error::Security(SecurityError::InternalError(format!(
                    "Entra integrated authentication did not run to completion: {e}"
                )))
            })?;
            match attempt {
                // `msqa` reports only OneAuth's transient statuses as
                // `ConnectionError`.
                Err(Error::ConnectionError(message)) if started.elapsed() < self.retry_budget => {
                    debug!(%message, "integrated: transient failure, retrying");
                    tokio::time::sleep(wait).await;
                    wait += wait;
                }
                other => return other,
            }
        }
    }

    #[cfg(not(windows))]
    async fn acquire(&self, spn: String, sts_url: String) -> TdsResult<String> {
        let transport = unix::ReqwestTransport::new()?;
        super::federated::acquire_token(
            &transport,
            std::sync::Arc::new(unix::GssapiIdentity),
            &sts_url,
            &spn,
            super::federated::RetryPolicy::default(),
        )
        .await
    }
}

#[async_trait]
impl EntraIdTokenFactory for IntegratedTokenFactory {
    async fn create_token(
        &self,
        spn: String,
        sts_url: String,
        _auth_method: TdsAuthenticationMethod,
    ) -> TdsResult<Vec<u8>> {
        let token = self.acquire(spn, sts_url).await?;
        Ok(super::encode_utf16le(&token))
    }
}

/// Production transport and identity for the federated flow.
#[cfg(not(windows))]
mod unix {
    use async_trait::async_trait;

    use super::super::federated::{
        HttpMethod, HttpRequest, HttpResponse, HttpTransport, KerberosIdentity,
    };
    use crate::core::TdsResult;
    use crate::error::Error;
    use crate::security::unix::{GssapiContext, default_principal_name};
    use crate::security::{SecurityContext, SecurityError};

    /// reqwest configured like msodbcsql's curl handle: https only, no
    /// redirects, and the same identifying headers.
    pub(super) struct ReqwestTransport {
        client: reqwest::Client,
    }

    impl ReqwestTransport {
        pub(super) fn new() -> TdsResult<Self> {
            let client = reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("AzureADAuthProvider")
                .build()
                .map_err(|e| {
                    Error::Security(SecurityError::InternalError(format!(
                        "could not create the HTTP client for Entra integrated authentication: {e}"
                    )))
                })?;
            Ok(Self { client })
        }
    }

    #[async_trait]
    impl HttpTransport for ReqwestTransport {
        async fn send(&self, request: &HttpRequest) -> TdsResult<HttpResponse> {
            let mut builder = match request.method {
                HttpMethod::Get => self.client.get(&request.url),
                HttpMethod::Post => self.client.post(&request.url),
            }
            .header("Pragma", "no-cache")
            .header("Accept", "*/*");
            for (name, value) in &request.headers {
                builder = builder.header(name, value);
            }
            if let Some(body) = &request.body {
                builder = builder.body(body.clone());
            }
            let transport_error = |e: reqwest::Error| {
                Error::ConnectionError(format!(
                    "Entra integrated authentication could not reach {}: {e}",
                    request.url
                ))
            };
            let response = builder.send().await.map_err(transport_error)?;
            let status = response.status().as_u16();
            let www_authenticate = response
                .headers()
                .get_all(reqwest::header::WWW_AUTHENTICATE)
                .iter()
                .filter_map(|v| v.to_str().ok().map(str::to_string))
                .collect();
            let body = response.text().await.map_err(transport_error)?;
            Ok(HttpResponse {
                status,
                www_authenticate,
                body,
            })
        }
    }

    /// The default credential cache, through mssql-tds's GSSAPI bindings.
    pub(super) struct GssapiIdentity;

    impl KerberosIdentity for GssapiIdentity {
        fn principal(&self) -> TdsResult<String> {
            default_principal_name().map_err(Error::Security)
        }

        fn negotiate_context(&self, host: &str) -> TdsResult<Box<dyn SecurityContext>> {
            let context = GssapiContext::for_http_negotiate(host).map_err(Error::Security)?;
            Ok(Box::new(context))
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn client_id_matches_msodbcsql() {
        // Parse.cpp:3606-3608.
        assert_eq!(PUBLIC_CLIENT_ID, "2c1229aa-16c5-4ff5-b46b-4f7fe2a2a9c8");
        assert_eq!(REDIRECT_URI, "https://sqlaad/");
    }

    #[test]
    fn retry_budget_follows_the_login_timeout() {
        assert_eq!(
            IntegratedTokenFactory::new(Some(30)).retry_budget,
            Duration::from_secs(30)
        );
        let default = Duration::from_secs(u64::from(DEFAULT_CONNECT_TIMEOUT_SECS));
        assert_eq!(IntegratedTokenFactory::new(None).retry_budget, default);
        assert_eq!(IntegratedTokenFactory::new(Some(0)).retry_budget, default);
    }
}
