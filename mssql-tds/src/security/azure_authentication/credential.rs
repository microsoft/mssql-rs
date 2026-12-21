// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Service-principal and managed-identity token acquisition through the Azure
//! SDK for Rust (`azure_identity`).
//!
//! Security notes:
//! - The STS authority comes from the server's FEDAUTHINFO and is where the
//!   service-principal secret is sent. Matching msodbcsql (via
//!   `azure-identity-cpp`) and the Azure SDK, the driver trusts the
//!   server-provided authority but requires it to be `https`; the host is not
//!   otherwise restricted. Residual risk: on a channel that is not
//!   certificate-validated (`EncryptionOptions::trust_server_certificate` set),
//!   a rogue or man-in-the-middle server could redirect the secret to an
//!   attacker-owned authority — use `EncryptionSetting::Strict` or a validated
//!   server certificate for service-principal auth.
//! - The service-principal secret travels in the Azure SDK token-request body;
//!   do not enable `azure_*` trace-level logging in production.
//! - Credentials (including the service-principal secret) are cached
//!   process-wide, keyed by identity (see `CREDENTIAL_CACHE`), so a secret can
//!   now outlive the connection that first supplied it for as long as the
//!   process runs — the standard trade-off for avoiding a per-connection AAD
//!   round-trip. Never `Debug`-format a `CredentialConfig` or log a cache key's
//!   inputs; the cache key itself carries only a digest of the secret.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use azure_core::cloud::{CloudConfiguration, CustomConfiguration};
use azure_core::credentials::{Secret, TokenCredential};
use azure_core::http::{ClientOptions, Transport};
use azure_identity::{
    ClientSecretCredential, ClientSecretCredentialOptions, ManagedIdentityCredential,
    ManagedIdentityCredentialOptions, UserAssignedId,
};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use super::{encode_utf16le, normalize_scope, split_sts_url};
use crate::connection::client_context::{EntraIdTokenFactory, TdsAuthenticationMethod};
use crate::core::TdsResult;
use crate::error::Error;

/// Credentials used to acquire a token.
///
/// Deliberately not `Debug`: the service-principal secret must never be logged.
///
/// Non-exhaustive so further credential kinds can be added without breaking
/// callers that match on it; each variant can still be constructed directly.
#[derive(Clone)]
#[non_exhaustive]
pub enum CredentialConfig {
    /// Service principal with a client secret.
    ServicePrincipalSecret {
        /// The application (client) id.
        client_id: String,
        /// The client secret.
        secret: Secret,
    },
    /// Managed identity.
    ManagedIdentity {
        /// Selects a user-assigned identity by its client id; object and
        /// resource ids are not supported. `None` uses the system-assigned
        /// identity.
        client_id: Option<String>,
    },
}

/// Acquires Azure access tokens via the Azure SDK during the FedAuth handshake.
///
/// Constructing it only captures the credentials. Nothing is built or
/// requested until the server asks for a token during login.
#[derive(Clone)]
pub struct AzureTokenFactory {
    config: CredentialConfig,
}

impl AzureTokenFactory {
    /// Creates a factory for `config`.
    pub fn new(config: CredentialConfig) -> Self {
        Self { config }
    }

    /// Derives the process-wide cache key for this factory's identity. For a
    /// service principal this is the authority/tenant (from the server-provided
    /// STS URL), client id, and a SHA-256 digest of the secret — never the
    /// secret itself. The digest must be collision-resistant: unlike a
    /// `DefaultHasher`/SipHash digest, which is only DoS-resistant and would
    /// let two different secrets alias into the same cache entry, SHA-256
    /// makes that practically impossible, so a secret rotation always misses
    /// the old entry instead of silently continuing to authenticate with a
    /// stale (possibly revoked) secret. Managed identity keys on client id
    /// alone (empty for the system-assigned identity): IMDS is scoped to the
    /// local machine, so no authority/tenant applies.
    fn cache_key(&self, sts_url: &str) -> TdsResult<CredentialCacheKey> {
        match &self.config {
            CredentialConfig::ServicePrincipalSecret { client_id, secret } => {
                let (authority_host, tenant_id) = split_sts_url(sts_url)?;
                Ok(CredentialCacheKey::ServicePrincipal {
                    authority_host,
                    tenant_id,
                    client_id: client_id.clone(),
                    secret_digest: digest(secret.secret()),
                })
            }
            CredentialConfig::ManagedIdentity { client_id } => {
                Ok(CredentialCacheKey::ManagedIdentity {
                    client_id: client_id.clone().unwrap_or_default(),
                })
            }
        }
    }

    /// Builds the Azure SDK credential for the configured method. For a service
    /// principal the server-provided STS URL selects the authority host; managed
    /// identity resolves via IMDS and ignores it.
    fn build_credential(&self, sts_url: &str) -> TdsResult<Arc<dyn TokenCredential>> {
        let client_options = self.client_options(sts_url)?;
        match &self.config {
            CredentialConfig::ServicePrincipalSecret { client_id, secret } => {
                let (_, tenant_id) = split_sts_url(sts_url)?;
                let credential: Arc<dyn TokenCredential> = ClientSecretCredential::new(
                    &tenant_id,
                    client_id.clone(),
                    secret.clone(),
                    Some(ClientSecretCredentialOptions { client_options }),
                )
                .map_err(|e| {
                    Error::ConnectionError(format!(
                        "failed to build service-principal credential: {e}"
                    ))
                })?;
                Ok(credential)
            }
            CredentialConfig::ManagedIdentity { client_id } => {
                // A non-empty client id selects a user-assigned identity.
                let user_assigned_id = client_id
                    .as_ref()
                    .filter(|id| !id.is_empty())
                    .map(|id| UserAssignedId::ClientId(id.clone()));
                let credential: Arc<dyn TokenCredential> =
                    ManagedIdentityCredential::new(Some(ManagedIdentityCredentialOptions {
                        user_assigned_id,
                        client_options,
                    }))
                    .map_err(|e| {
                        Error::ConnectionError(format!(
                            "failed to build managed-identity credential: {e}"
                        ))
                    })?;
                Ok(credential)
            }
        }
    }

    /// Every method sends token requests through [`token_http_client`]; a
    /// service principal also takes its authority host from the STS URL.
    fn client_options(&self, sts_url: &str) -> TdsResult<ClientOptions> {
        let options = ClientOptions {
            transport: Some(Transport::new(Arc::new(token_http_client()?))),
            ..Default::default()
        };
        match &self.config {
            CredentialConfig::ServicePrincipalSecret { .. } => {
                let (authority_host, _) = split_sts_url(sts_url)?;
                // `CustomConfiguration` is `#[non_exhaustive]`, so it must be
                // built by mutating a default (a struct literal cannot name a
                // non_exhaustive foreign type); the field-reassign lint does not
                // fire on it.
                let mut custom = CustomConfiguration::default();
                custom.authority_host = authority_host;
                Ok(ClientOptions {
                    cloud: Some(Arc::new(CloudConfiguration::Custom(custom))),
                    ..options
                })
            }
            CredentialConfig::ManagedIdentity { .. } => Ok(options),
        }
    }
}

#[async_trait]
impl EntraIdTokenFactory for AzureTokenFactory {
    async fn create_token(
        &self,
        spn: String,
        sts_url: String,
        _auth_method: TdsAuthenticationMethod,
    ) -> TdsResult<Vec<u8>> {
        let scope = normalize_scope(&spn);
        let scopes: &[&str] = &[scope.as_str()];

        // Reuse the process-wide credential for this identity instead of
        // building a new one (and re-authenticating) on every connection.
        let key = self.cache_key(&sts_url)?;
        let credential = cached_credential(key, || self.build_credential(&sts_url))?;

        let access_token = credential.get_token(scopes, None).await.map_err(|e| {
            Error::ConnectionError(format!("Entra ID token acquisition failed: {e}"))
        })?;

        Ok(encode_utf16le(access_token.token.secret()))
    }
}

/// Identifies a distinct Entra ID identity for the process-wide credential
/// cache ([`CREDENTIAL_CACHE`]). Two factories that produce equal keys are
/// guaranteed to represent the same tenant/client/secret (or the same managed
/// identity) and may safely share one credential instance.
///
/// `Debug` is gated to `cfg(test)` rather than derived unconditionally: the
/// module never logs a cache key's contents (tenant, client id, secret
/// digest), and gating this makes a future `debug!(?key, ...)` a compile
/// error in production code instead of a convention someone has to remember.
#[derive(Clone, PartialEq, Eq, Hash)]
#[cfg_attr(test, derive(Debug))]
enum CredentialCacheKey {
    ServicePrincipal {
        authority_host: String,
        tenant_id: String,
        client_id: String,
        secret_digest: [u8; 32],
    },
    ManagedIdentity {
        /// Empty for the system-assigned identity.
        client_id: String,
    },
}

impl CredentialCacheKey {
    /// A static, identifier-free label for tracing: enough to tell which
    /// auth method a cache hit/miss was for without logging any part of the
    /// identity itself (tenant, client id, or secret digest).
    fn label(&self) -> &'static str {
        match self {
            CredentialCacheKey::ServicePrincipal { .. } => "service principal",
            CredentialCacheKey::ManagedIdentity { .. } => "managed identity",
        }
    }
}

/// Collision-resistant digest used only as a process-local cache-key
/// discriminator — never persisted, logged, or compared against
/// attacker-controlled input. SHA-256 (rather than a `DefaultHasher`/SipHash
/// digest) is what makes two different secrets practically un-collidable, so
/// a rotated secret always misses the old cache entry instead of an attacker
/// — or bad luck — being able to alias a new secret onto a stale credential.
fn digest(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

/// The SDK's default reqwest client without idle-connection pooling. A pooled
/// connection is driven by the runtime that opened it, and a cached credential
/// is reused from other runtimes, such as mssql-odbc's per-connection ones.
fn token_http_client() -> TdsResult<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| Error::ConnectionError(format!("failed to build the Entra HTTP client: {e}")))
}

/// Entra ID credentials, shared process-wide so a burst of new connections for
/// the same identity triggers one token acquisition instead of one per
/// connection (AB#46409). Each `azure_identity` credential already carries its
/// own per-scope, expiry-aware token cache internally, so sharing the
/// credential *instance* is enough to share tokens too — this map never
/// stores raw tokens itself, which keeps expiry/refresh entirely in the
/// already-tested Azure SDK code path. Exceeds msodbcsql parity rather than
/// closing a gap — see the PR description and AB#46409 for the C++ driver
/// comparison.
///
/// Unbounded like the interactive path's cache in `msqa.rs`: entries are
/// never evicted, so a process that cycles through many distinct identities
/// or rotates a secret repeatedly retains one entry per identity/secret it
/// has ever seen for the life of the process. Acceptable for the same reason
/// as that cache — realistic deployments use a small, stable set of
/// identities — but a candidate for follow-up if that stops holding.
static CREDENTIAL_CACHE: OnceLock<Mutex<HashMap<CredentialCacheKey, Arc<dyn TokenCredential>>>> =
    OnceLock::new();

/// Returns the cached credential for `key`, building and caching one via
/// `build` on a miss. Held across `build` deliberately: constructing a
/// credential is local config assembly (no I/O, no `.await`), so the lock is
/// never held across a blocking or network operation — the token request
/// itself always runs after this returns.
///
/// Logs a hit/miss at `debug` (identity kind only — never the tenant, client
/// id, or secret digest) so a connection storm's throttling behavior can be
/// correlated against actual cache effectiveness in production traces.
///
/// Recovers from a poisoned lock rather than propagating an error: unlike an
/// ODBC handle's `*.inner` mutex, `CREDENTIAL_CACHE` is a `static` that never
/// un-poisons itself, so treating poison as fatal here would fail Entra auth
/// for the rest of the process instead of just the one call in flight (see
/// `cached_credential_recovers_from_a_poisoned_lock` for the full case).
fn cached_credential(
    key: CredentialCacheKey,
    build: impl FnOnce() -> TdsResult<Arc<dyn TokenCredential>>,
) -> TdsResult<Arc<dyn TokenCredential>> {
    let cache = CREDENTIAL_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache.lock().unwrap_or_else(|poisoned| {
        warn!("entra: credential cache mutex was poisoned by a prior panic; recovering its state rather than failing Entra auth process-wide");
        poisoned.into_inner()
    });

    if let Some(existing) = cache.get(&key) {
        debug!(kind = key.label(), "entra: reusing cached credential");
        return Ok(Arc::clone(existing));
    }

    debug!(
        kind = key.label(),
        "entra: credential cache miss, acquiring a new credential"
    );
    let credential = build()?;
    cache.insert(key, Arc::clone(&credential));
    Ok(credential)
}

#[cfg(test)]
mod tests {
    use super::*;

    use azure_core::credentials::{AccessToken, TokenRequestOptions};
    use azure_core::time::{Duration, OffsetDateTime};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A [`TokenCredential`] that counts calls and mints a distinct token each
    /// time, so a test can prove whether it was reused or rebuilt, and whether
    /// `get_token` was actually invoked (vs. a stale value cached above it).
    #[derive(Debug, Default)]
    struct CountingCredential {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl TokenCredential for CountingCredential {
        async fn get_token(
            &self,
            _scopes: &[&str],
            _options: Option<TokenRequestOptions<'_>>,
        ) -> azure_core::Result<AccessToken> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(AccessToken::new(
                format!("token-{call}"),
                OffsetDateTime::now_utc() + Duration::seconds(3600),
            ))
        }
    }

    fn counting_credential() -> TdsResult<Arc<dyn TokenCredential>> {
        Ok(Arc::new(CountingCredential::default()))
    }

    #[test]
    fn service_principal_key_differs_by_tenant_client_and_secret() {
        let sts = "https://login.microsoftonline.com/tenant-a";
        let base = AzureTokenFactory::new(CredentialConfig::ServicePrincipalSecret {
            client_id: "cache-key-client".to_string(),
            secret: Secret::from("cache-key-secret-1".to_string()),
        });
        let same_again = AzureTokenFactory::new(CredentialConfig::ServicePrincipalSecret {
            client_id: "cache-key-client".to_string(),
            secret: Secret::from("cache-key-secret-1".to_string()),
        });
        let different_secret = AzureTokenFactory::new(CredentialConfig::ServicePrincipalSecret {
            client_id: "cache-key-client".to_string(),
            secret: Secret::from("cache-key-secret-2".to_string()),
        });
        let different_client = AzureTokenFactory::new(CredentialConfig::ServicePrincipalSecret {
            client_id: "cache-key-client-2".to_string(),
            secret: Secret::from("cache-key-secret-1".to_string()),
        });
        let different_tenant_sts = "https://login.microsoftonline.com/tenant-b";

        let base_key = base.cache_key(sts).unwrap();
        assert_eq!(base_key, same_again.cache_key(sts).unwrap());
        assert_ne!(
            base_key,
            different_secret.cache_key(sts).unwrap(),
            "different secrets must not share a cache entry"
        );
        assert_ne!(
            base_key,
            different_client.cache_key(sts).unwrap(),
            "different client ids must not share a cache entry"
        );
        assert_ne!(
            base_key,
            base.cache_key(different_tenant_sts).unwrap(),
            "different tenants must not share a cache entry"
        );
    }

    #[test]
    fn digest_is_deterministic_sha256_not_a_weak_hash() {
        // Pins the fix for a real review finding: a `DefaultHasher`/SipHash
        // digest is only DoS-resistant, not collision-resistant, so a
        // rotated secret could alias onto a stale cached credential. SHA-256
        // (32 bytes, deterministic, and distinguishing secrets that differ by
        // a single character) is what makes that practically impossible.
        assert_eq!(digest("same-secret"), digest("same-secret"));
        assert_ne!(digest("secret-a"), digest("secret-b"));
        assert_ne!(
            digest("secret"),
            digest("Secret"),
            "digest must be case-sensitive over the raw secret bytes"
        );
        assert_eq!(digest("x").len(), 32, "SHA-256 output is 32 bytes");
    }

    #[test]
    fn managed_identity_key_distinguishes_system_and_user_assigned() {
        let system = AzureTokenFactory::new(CredentialConfig::ManagedIdentity { client_id: None });
        let user_a = AzureTokenFactory::new(CredentialConfig::ManagedIdentity {
            client_id: Some("uid-cache-key-a".to_string()),
        });
        let user_b = AzureTokenFactory::new(CredentialConfig::ManagedIdentity {
            client_id: Some("uid-cache-key-b".to_string()),
        });

        let system_key = system.cache_key("unused").unwrap();
        let user_a_key = user_a.cache_key("unused").unwrap();
        assert_ne!(system_key, user_a_key);
        assert_ne!(user_a_key, user_b.cache_key("unused").unwrap());
        // The STS URL is ignored for managed identity: IMDS is machine-local.
        assert_eq!(
            system_key,
            system.cache_key("https://any.example/tenant").unwrap()
        );
    }

    #[test]
    fn cache_key_label_is_identity_free() {
        // The label feeds a `debug!` trace: it must say which auth method a
        // cache hit/miss was for without ever including the tenant, client
        // id, or secret digest.
        let sp = CredentialCacheKey::ServicePrincipal {
            authority_host: "https://login.microsoftonline.com".to_string(),
            tenant_id: "some-tenant".to_string(),
            client_id: "some-client".to_string(),
            secret_digest: digest("some-secret"),
        };
        let mi = CredentialCacheKey::ManagedIdentity {
            client_id: "some-client".to_string(),
        };
        assert_eq!(sp.label(), "service principal");
        assert_eq!(mi.label(), "managed identity");
        assert!(!sp.label().contains("some-tenant"));
        assert!(!sp.label().contains("some-client"));
    }

    #[test]
    fn constructing_a_factory_builds_no_credential_and_registers_nothing() {
        let factory = AzureTokenFactory::new(CredentialConfig::ManagedIdentity {
            client_id: Some("constructed-but-never-used".to_string()),
        });
        let key = factory.cache_key("unused").unwrap();

        let cache = CREDENTIAL_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        assert!(!cache.lock().unwrap().contains_key(&key));
        assert!(
            crate::connection::client_context::ClientContext::default()
                .auth_method_map
                .is_empty(),
            "mssql-tds must not register a factory on its own"
        );
    }

    #[test]
    fn cached_credential_reuses_the_same_instance_on_a_hit() {
        let key = CredentialCacheKey::ManagedIdentity {
            client_id: "cached-credential-hit".to_string(),
        };
        let build_calls = AtomicUsize::new(0);
        let build = || {
            build_calls.fetch_add(1, Ordering::SeqCst);
            counting_credential()
        };

        let first = cached_credential(key.clone(), build).unwrap();
        let second = cached_credential(key, build).unwrap();

        assert!(
            Arc::ptr_eq(&first, &second),
            "a cache hit must return the same credential instance"
        );
        assert_eq!(build_calls.load(Ordering::SeqCst), 1, "build must run once");
    }

    #[test]
    fn cached_credential_never_shares_across_distinct_identities() {
        let key_a = CredentialCacheKey::ManagedIdentity {
            client_id: "cached-credential-distinct-a".to_string(),
        };
        let key_b = CredentialCacheKey::ManagedIdentity {
            client_id: "cached-credential-distinct-b".to_string(),
        };

        let a = cached_credential(key_a, counting_credential).unwrap();
        let b = cached_credential(key_b, counting_credential).unwrap();

        assert!(
            !Arc::ptr_eq(&a, &b),
            "distinct identities must never share a credential"
        );
    }

    #[test]
    fn cached_credential_recovers_from_a_poisoned_lock() {
        // Runs in its own process under nextest, so poisoning the static
        // cache here cannot affect any other test.
        let key = CredentialCacheKey::ManagedIdentity {
            client_id: "cached-credential-poison-recovery".to_string(),
        };

        let cache = CREDENTIAL_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = cache.lock().unwrap();
            panic!("deliberately poisoning the credential cache lock for this test");
        }));
        assert!(poisoned.is_err());
        assert!(cache.is_poisoned());

        // The reasoning on `cached_credential`: recovering here (instead of
        // propagating an error, as an ODBC handle mutex would) is what keeps
        // one unrelated panic from permanently failing Entra auth for the
        // rest of the process.
        let credential = cached_credential(key, counting_credential);
        assert!(
            credential.is_ok(),
            "poison recovery must not fail Entra auth process-wide"
        );
    }

    #[test]
    fn cached_credential_does_not_freeze_the_token_it_returns() {
        // Caching the *credential* must not accidentally cache the *token*:
        // each call through the shared instance should still reach the
        // delegate, which is what lets it refresh an expiring token. This is
        // the property that stands in for expiry here — actual expiry/refresh
        // timing is delegated to azure_identity's own tested token cache
        // (`azure_identity::cache::TokenCache`), not reimplemented locally.
        let key = CredentialCacheKey::ManagedIdentity {
            client_id: "cached-credential-refresh".to_string(),
        };
        let credential = cached_credential(key.clone(), counting_credential).unwrap();
        let same_credential =
            cached_credential(key, || panic!("must be a cache hit, not a rebuild")).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime");
        let scopes = ["https://database.windows.net/.default"];
        let token1 = runtime
            .block_on(same_credential.get_token(&scopes, None))
            .expect("first token request succeeds");
        let token2 = runtime
            .block_on(credential.get_token(&scopes, None))
            .expect("second token request succeeds");

        assert_ne!(
            token1.token.secret(),
            token2.token.secret(),
            "each call must reach the shared credential rather than a frozen cached token"
        );
    }

    /// Serves `body` with `200 OK` to every HTTP/1.1 request on a connection,
    /// keeping the connection open, so a pooling client would reuse it.
    fn serve_keep_alive(
        listener: std::net::TcpListener,
        body: &'static str,
    ) -> tokio::runtime::Runtime {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("server runtime");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        server.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            while let Ok((mut socket, _)) = listener.accept().await {
                let reply = reply.clone();
                tokio::spawn(async move {
                    let mut pending = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        pending.extend_from_slice(&chunk[..read]);
                        while let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                            pending.drain(..end + 4);
                            if socket.write_all(reply.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        server
    }

    fn connection_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime")
    }

    /// A cached credential is used from whichever runtime the next login runs
    /// on, and mssql-odbc gives each connection its own `current_thread`
    /// runtime, which only makes progress inside its own `block_on`. A pooled
    /// HTTP/1 connection is driven by a task spawned on the runtime that opened
    /// it, so a second runtime reusing it stalls while the first sits idle.
    #[test]
    fn a_token_request_never_waits_on_the_runtime_of_an_earlier_one() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a local listener");
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let _server = serve_keep_alive(listener, "ok");

        let client = token_http_client().expect("build the token HTTP client");
        let fetch = |runtime: &tokio::runtime::Runtime| {
            runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    client.get(&url).send().await?.text().await
                })
                .await
            })
        };

        let first = connection_runtime();
        assert_eq!(fetch(&first).expect("first request").unwrap(), "ok");

        // `first` stays alive but idle, as an open connection between calls does.
        let second = connection_runtime();
        let reply = fetch(&second)
            .expect("a token request stalled behind a connection driven by another, idle runtime");
        assert_eq!(reply.unwrap(), "ok");
        drop(first);
    }

    /// The same stall end to end, through the credential `create_token` builds
    /// and caches. Managed identity is the reachable source: its App Service
    /// endpoint comes from the environment and accepts plain HTTP, while a
    /// service principal's authority must be HTTPS.
    #[test]
    fn a_cached_credential_never_waits_on_the_runtime_of_an_earlier_login() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a local listener");
        let endpoint = format!("http://{}/msi/token", listener.local_addr().unwrap());
        // SAFETY: set before this test starts any thread, and nextest runs each
        // test in its own process, so nothing reads the environment concurrently.
        unsafe {
            std::env::set_var("IDENTITY_ENDPOINT", &endpoint);
            std::env::set_var("IDENTITY_HEADER", "wiring-test");
        }
        let _server = serve_keep_alive(
            listener,
            r#"{"access_token":"t","expires_on":"4102444800","token_type":"Bearer","resource":"r"}"#,
        );
        let factory = AzureTokenFactory::new(CredentialConfig::ManagedIdentity {
            client_id: Some("wiring-test-identity".to_string()),
        });
        // A different resource each time, so the credential's token cache misses.
        let login = |runtime: &tokio::runtime::Runtime, spn: &str| {
            let token = factory.create_token(
                spn.to_string(),
                String::new(),
                TdsAuthenticationMethod::ActiveDirectoryManagedIdentity,
            );
            runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), token).await
            })
        };

        let first = connection_runtime();
        login(&first, "https://first.example/")
            .expect("first login")
            .expect("first token");

        let second = connection_runtime();
        login(&second, "https://second.example/")
            .expect("a token request stalled behind a connection driven by another, idle runtime")
            .expect("second token");
        drop(first);
    }

    /// The SDK's default transport (`None`) pools, so a credential built
    /// without [`token_http_client`] reintroduces the stall pinned above.
    #[test]
    fn every_credential_sends_through_the_unpooled_token_client() {
        let sts = "https://login.microsoftonline.com/tenant-a";
        let factories = [
            AzureTokenFactory::new(CredentialConfig::ServicePrincipalSecret {
                client_id: "transport-client".to_string(),
                secret: Secret::from("transport-secret".to_string()),
            }),
            AzureTokenFactory::new(CredentialConfig::ManagedIdentity { client_id: None }),
        ];
        for factory in &factories {
            let options = factory.client_options(sts).unwrap();
            assert!(
                options.transport.is_some(),
                "a credential fell back to the SDK's pooling transport"
            );
        }
        assert!(
            factories[0].client_options(sts).unwrap().cloud.is_some(),
            "a service principal must keep the authority host from the STS URL"
        );
    }
}
