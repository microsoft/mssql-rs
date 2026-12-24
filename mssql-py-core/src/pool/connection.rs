// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mssql_tds::connection::{
    client_context::{ClientContext, ColumnEncryptionSetting, TdsAuthenticationMethod},
    tds_client::TdsClient,
};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::CancelHandle;
use mssql_tds::security::IntegratedIdentity;
use tokio::time::Instant;

use super::auth::RecoveryAuth;
use super::error::{OpenError, PoolError, PoolResult};

/// Accepts the key adapter's fingerprint, never a connection string or token.
#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct PoolKey {
    fingerprint: Box<[u8]>,
    exact_token_family: Option<Box<[u8]>>,
}

impl PoolKey {
    /// Rejects empty fingerprints; the caller owns canonicalization.
    pub(crate) fn new(fingerprint: Box<[u8]>) -> PoolResult<Self> {
        if fingerprint.is_empty() {
            return Err(PoolError::InvalidRequest {
                field: "key",
                reason: "must not be empty",
            });
        }
        Ok(Self {
            fingerprint,
            exact_token_family: None,
        })
    }

    /// Marks a key as one exact-token generation in a bounded rotation family.
    pub(crate) fn exact_token(fingerprint: Box<[u8]>, family: Box<[u8]>) -> PoolResult<Self> {
        let mut key = Self::new(fingerprint)?;
        if family.is_empty() {
            return Err(PoolError::InvalidRequest {
                field: "key",
                reason: "exact-token family must not be empty",
            });
        }
        key.exact_token_family = Some(family);
        Ok(key)
    }

    pub(super) fn exact_token_family(&self) -> Option<&[u8]> {
        self.exact_token_family.as_deref()
    }
}

impl fmt::Debug for PoolKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PoolKey([REDACTED])")
    }
}

/// Opaque identity/credential-version binding supplied by the authentication adapter.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct AuthBinding(Box<[u8]>);

impl AuthBinding {
    /// Rejects empty bindings; the caller owns identity and credential-version mapping.
    pub(crate) fn new(fingerprint: Box<[u8]>) -> PoolResult<Self> {
        if fingerprint.is_empty() {
            return Err(PoolError::InvalidRequest {
                field: "auth_binding",
                reason: "must not be empty",
            });
        }
        Ok(Self(fingerprint))
    }
}

impl fmt::Debug for AuthBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AuthBinding([REDACTED])")
    }
}

/// One already-resolved opaque token and optional provider-supplied expiry.
pub(crate) struct ResolvedAccessToken {
    token: String,
    expires_on: Option<DateTime<Utc>>,
}

impl ResolvedAccessToken {
    pub(crate) fn new(token: String, expires_on: Option<DateTime<Utc>>) -> PoolResult<Self> {
        if token.is_empty() {
            return Err(PoolError::InvalidRequest {
                field: "authentication",
                reason: "resolved access token must not be empty",
            });
        }
        Ok(Self { token, expires_on })
    }

    pub(crate) fn into_parts(self) -> (String, Option<DateTime<Utc>>) {
        (self.token, self.expires_on)
    }
}

impl fmt::Debug for ResolvedAccessToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ResolvedAccessToken([REDACTED])")
    }
}

/// Expiry information for evaluating token reuse, not a credential-refresh policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TokenExpiry {
    /// No token-expiry policy applies to this authentication method.
    NonToken,
    /// Known validity captured from the successful login attempt.
    Known(TokenValidity),
    /// An exact token's unavailable expiry is unknown, not unlimited.
    UnknownRawToken,
}

/// Keeps the original monotonic bound through idle storage, so a wall-clock
/// rollback cannot extend reuse.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TokenValidity {
    pub(crate) utc: DateTime<Utc>,
    deadline: Instant,
}

impl TokenValidity {
    pub(crate) fn new(utc: DateTime<Utc>, margin: Duration) -> PoolResult<Self> {
        let now = Instant::now();
        let remaining = (utc - Utc::now())
            .to_std()
            .map_err(|_| PoolError::TokenExpired)?;
        let deadline = now.checked_add(remaining).ok_or(PoolError::TokenExpired)?;
        let validity = Self { utc, deadline };
        validity.verify(margin)?;
        Ok(validity)
    }

    pub(crate) fn verify(&self, margin: Duration) -> PoolResult<()> {
        if !(self.utc - Utc::now())
            .to_std()
            .is_ok_and(|remaining| remaining > margin)
            || self.deadline.saturating_duration_since(Instant::now()) <= margin
        {
            return Err(PoolError::TokenExpired);
        }
        Ok(())
    }

    fn conservative(&self, other: &Self) -> Self {
        Self {
            utc: if self.utc <= other.utc {
                self.utc
            } else {
                other.utc
            },
            deadline: self.deadline.min(other.deadline),
        }
    }
}

/// Authentication binding and expiry reported by a physical open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AuthMetadata {
    pub(crate) binding: AuthBinding,
    pub(crate) expiry: TokenExpiry,
}

impl AuthMetadata {
    /// Compares fingerprints only; it does not verify the server's login principal.
    pub(crate) fn verify_binding(&self, expected: &AuthBinding) -> PoolResult<()> {
        if self.binding != *expected {
            return Err(PoolError::IdentityMismatch);
        }
        Ok(())
    }
}

enum ConnectAuth {
    SqlPassword,
    ManagedIdentity {
        tenant: String,
        principal_id: Option<String>,
    },
    ServicePrincipal {
        tenant: String,
    },
    ExactToken {
        expiry: TokenExpiry,
    },
    /// The caller's OS identity, read before lookup; a physical login must use it.
    Integrated {
        identity: IntegratedIdentity,
    },
}

/// Caller-validated connection options and expected authentication binding.
pub(crate) struct ConnectSpec {
    context: ClientContext,
    expected_auth: AuthBinding,
    auth: ConnectAuth,
}

impl ConnectSpec {
    /// Takes ownership of effective options without repeating caller validation.
    pub(crate) fn new(context: ClientContext, expected_auth: AuthBinding) -> Self {
        Self {
            context,
            expected_auth,
            auth: ConnectAuth::SqlPassword,
        }
    }

    /// `identity` is the caller's, read before lookup; a physical login must
    /// use it.
    pub(crate) fn integrated(
        context: ClientContext,
        expected_auth: AuthBinding,
        identity: IntegratedIdentity,
    ) -> Self {
        Self {
            context,
            expected_auth,
            auth: ConnectAuth::Integrated { identity },
        }
    }

    /// The tenant must come from trusted configuration, not FEDAUTHINFO or token claims.
    pub(crate) fn managed_identity(
        context: ClientContext,
        expected_auth: AuthBinding,
        tenant: String,
        principal_id: Option<String>,
    ) -> Self {
        Self {
            context,
            expected_auth,
            auth: ConnectAuth::ManagedIdentity {
                tenant,
                principal_id,
            },
        }
    }

    pub(crate) fn exact_token(
        context: ClientContext,
        expected_auth: AuthBinding,
        expiry: TokenExpiry,
    ) -> Self {
        Self {
            context,
            expected_auth,
            auth: ConnectAuth::ExactToken { expiry },
        }
    }

    pub(crate) fn service_principal(
        context: ClientContext,
        expected_auth: AuthBinding,
        tenant: String,
    ) -> Self {
        Self {
            context,
            expected_auth,
            auth: ConnectAuth::ServicePrincipal { tenant },
        }
    }

    pub(crate) fn entra_tenant(&self) -> Option<&str> {
        match &self.auth {
            ConnectAuth::ManagedIdentity { tenant, .. }
            | ConnectAuth::ServicePrincipal { tenant } => Some(tenant),
            ConnectAuth::SqlPassword
            | ConnectAuth::ExactToken { .. }
            | ConnectAuth::Integrated { .. } => None,
        }
    }

    pub(crate) fn exact_token_expiry(&self) -> Option<&TokenExpiry> {
        match &self.auth {
            ConnectAuth::ExactToken { expiry } => Some(expiry),
            ConnectAuth::SqlPassword
            | ConnectAuth::ManagedIdentity { .. }
            | ConnectAuth::ServicePrincipal { .. }
            | ConnectAuth::Integrated { .. } => None,
        }
    }

    pub(super) fn verify_open_auth(&self, margin: Duration) -> PoolResult<()> {
        if let ConnectAuth::ExactToken {
            expiry: TokenExpiry::Known(validity),
        } = &self.auth
        {
            validity.verify(margin)?;
        }
        Ok(())
    }

    pub(crate) fn managed_identity_principal_id(&self) -> Option<&str> {
        match &self.auth {
            ConnectAuth::ManagedIdentity { principal_id, .. } => principal_id.as_deref(),
            ConnectAuth::SqlPassword
            | ConnectAuth::ServicePrincipal { .. }
            | ConnectAuth::ExactToken { .. }
            | ConnectAuth::Integrated { .. } => None,
        }
    }

    pub(crate) fn integrated_identity(&self) -> Option<&IntegratedIdentity> {
        match &self.auth {
            ConnectAuth::Integrated { identity } => Some(identity),
            ConnectAuth::SqlPassword
            | ConnectAuth::ManagedIdentity { .. }
            | ConnectAuth::ServicePrincipal { .. }
            | ConnectAuth::ExactToken { .. } => None,
        }
    }

    pub(crate) fn context(&self) -> &ClientContext {
        &self.context
    }
    pub(crate) fn expected_auth(&self) -> &AuthBinding {
        &self.expected_auth
    }

    pub(super) fn validate_pool(&self) -> PoolResult<()> {
        let context = self.context();
        let supported = match (&context.tds_authentication_method, &self.auth) {
            (TdsAuthenticationMethod::Password, ConnectAuth::SqlPassword) => {
                context.access_token.is_none()
            }
            (
                TdsAuthenticationMethod::ActiveDirectoryManagedIdentity,
                ConnectAuth::ManagedIdentity { principal_id, .. },
            ) => {
                context.access_token.is_none()
                    && context.password.is_empty()
                    && if context.user_name.is_empty() {
                        principal_id
                            .as_deref()
                            .and_then(|value| uuid::Uuid::try_parse(value).ok())
                            .is_some_and(|value| !value.is_nil())
                    } else {
                        principal_id.is_none()
                            && uuid::Uuid::try_parse(&context.user_name)
                                .is_ok_and(|client_id| !client_id.is_nil())
                    }
            }
            (
                TdsAuthenticationMethod::ActiveDirectoryServicePrincipal,
                ConnectAuth::ServicePrincipal { .. },
            ) => {
                context.access_token.is_none()
                    && uuid::Uuid::try_parse(&context.user_name)
                        .is_ok_and(|client_id| !client_id.is_nil())
                    && !context.password.is_empty()
            }
            (TdsAuthenticationMethod::SSPI, ConnectAuth::Integrated { identity }) => {
                !identity.principal().is_empty()
                    && context.access_token.is_none()
                    && context.user_name.is_empty()
                    && context.password.is_empty()
                    && context.security_context_provider.is_none()
            }
            (TdsAuthenticationMethod::AccessToken, ConnectAuth::ExactToken { .. }) => {
                context
                    .access_token
                    .as_ref()
                    .is_some_and(|token| !token.is_empty())
                    && context.user_name.is_empty()
                    && context.password.is_empty()
                    && context.connect_retry_count == 0
            }
            _ => false,
        };
        if !supported || !context.auth_method_map.is_empty() || !context.change_password.is_empty()
        {
            return Err(PoolError::InvalidRequest {
                field: "authentication",
                reason: "prepared authentication metadata does not match the connection context",
            });
        }
        if context.column_encryption_setting != ColumnEncryptionSetting::Disabled {
            return Err(PoolError::InvalidRequest {
                field: "column_encryption",
                reason: "pooled cache isolation is not yet verified",
            });
        }
        context
            .validate()
            .map_err(|error| PoolError::Open(OpenError::Tds(Box::new(error))))
    }
}

/// Moves a physical client and its authentication metadata without shared ownership.
pub(crate) struct OpenedConnection {
    client: TdsClient,
    auth: AuthMetadata,
    recovery: Option<RecoveryAuth>,
}

impl OpenedConnection {
    pub(crate) fn new(client: TdsClient, auth: AuthMetadata) -> Self {
        Self {
            client,
            auth,
            recovery: None,
        }
    }

    pub(super) fn with_recovery(
        client: TdsClient,
        auth: AuthMetadata,
        recovery: RecoveryAuth,
    ) -> Self {
        Self {
            client,
            auth,
            recovery: Some(recovery),
        }
    }

    pub(super) fn recovery_auth(&self) -> Option<&RecoveryAuth> {
        self.recovery.as_ref()
    }

    /// Transfers the client and authentication metadata to their next owner.
    pub(crate) fn into_parts(self) -> (TdsClient, AuthMetadata) {
        (self.client, self.auth)
    }

    pub(crate) fn client_mut(&mut self) -> &mut TdsClient {
        &mut self.client
    }

    pub(crate) fn token_validity(&self) -> Option<TokenValidity> {
        match &self.auth.expiry {
            TokenExpiry::Known(validity) => Some(validity.clone()),
            TokenExpiry::NonToken | TokenExpiry::UnknownRawToken => None,
        }
    }

    pub(super) fn record_auth(&mut self, auth: AuthMetadata) -> PoolResult<()> {
        auth.verify_binding(&self.auth.binding)?;
        self.auth = auth;
        Ok(())
    }

    pub(super) fn prepare_auth(&mut self, spec: &ConnectSpec, margin: Duration) -> PoolResult<()> {
        self.auth.verify_binding(spec.expected_auth())?;
        if let ConnectAuth::ExactToken { expiry } = &spec.auth {
            self.auth.expiry = match (&self.auth.expiry, expiry) {
                (TokenExpiry::UnknownRawToken, TokenExpiry::UnknownRawToken) => {
                    TokenExpiry::UnknownRawToken
                }
                (TokenExpiry::Known(stored), TokenExpiry::Known(current)) => {
                    stored.verify(margin)?;
                    current.verify(margin)?;
                    TokenExpiry::Known(stored.conservative(current))
                }
                _ => {
                    return Err(PoolError::InvalidRequest {
                        field: "authentication",
                        reason: "exact-token expiry metadata does not match its pool key",
                    });
                }
            };
        }
        self.verify_auth(spec, margin)
    }

    pub(crate) fn verify_auth(&self, spec: &ConnectSpec, margin: Duration) -> PoolResult<()> {
        self.auth.verify_binding(spec.expected_auth())?;
        match (&self.auth.expiry, &spec.auth) {
            (TokenExpiry::NonToken, ConnectAuth::SqlPassword | ConnectAuth::Integrated { .. })
                if self.recovery.is_none() =>
            {
                Ok(())
            }
            (
                TokenExpiry::Known(validity),
                ConnectAuth::ManagedIdentity { .. } | ConnectAuth::ServicePrincipal { .. },
            ) if self.recovery.is_some() => validity.verify(margin),
            (
                TokenExpiry::Known(validity),
                ConnectAuth::ExactToken {
                    expiry: TokenExpiry::Known(current),
                },
            ) if self.recovery.is_none() => {
                validity.verify(margin)?;
                current.verify(margin)
            }
            (
                TokenExpiry::UnknownRawToken,
                ConnectAuth::ExactToken {
                    expiry: TokenExpiry::UnknownRawToken,
                },
            ) if self.recovery.is_none() => Ok(()),
            _ => Err(PoolError::InvalidRequest {
                field: "authentication",
                reason: "login metadata does not match the prepared authentication mode",
            }),
        }
    }
}

pub(crate) struct SqlConnectionFactory;

async fn open_client(spec: &ConnectSpec, cancel: &CancelHandle) -> Result<TdsClient, OpenError> {
    TdsConnectionProvider {}
        .create_client(
            spec.context().clone(),
            &spec.context().data_source,
            Some(cancel),
        )
        .await
        .map_err(|error| OpenError::Tds(Box::new(error)))
}

#[async_trait]
impl ConnectionFactory for SqlConnectionFactory {
    async fn open(
        &self,
        spec: &ConnectSpec,
        cancel: &CancelHandle,
    ) -> Result<OpenedConnection, OpenError> {
        let client = open_client(spec, cancel).await?;
        Ok(OpenedConnection::new(
            client,
            AuthMetadata {
                binding: spec.expected_auth().clone(),
                expiry: TokenExpiry::NonToken,
            },
        ))
    }
}

/// Physical opens can only reuse the token already frozen into `ConnectSpec`.
pub(crate) struct ExactTokenConnectionFactory;

#[async_trait]
impl ConnectionFactory for ExactTokenConnectionFactory {
    async fn open(
        &self,
        spec: &ConnectSpec,
        cancel: &CancelHandle,
    ) -> Result<OpenedConnection, OpenError> {
        let expiry = spec.exact_token_expiry().cloned().ok_or_else(|| {
            OpenError::Provider(Box::new(PoolError::InvalidRequest {
                field: "authentication",
                reason: "exact-token factory requires exact-token preparation",
            }))
        })?;
        let client = open_client(spec, cancel).await?;
        Ok(OpenedConnection::new(
            client,
            AuthMetadata {
                binding: spec.expected_auth().clone(),
                expiry,
            },
        ))
    }
}

/// Opens physical connections with per-call options, not shared request state.
#[async_trait]
pub(crate) trait ConnectionFactory: Send + Sync {
    /// The caller must enforce deadlines and settle any transport or provider work.
    async fn open(
        &self,
        spec: &ConnectSpec,
        cancel: &CancelHandle,
    ) -> Result<OpenedConnection, OpenError>;
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn keys_and_bindings_are_opaque_and_distinct() {
        let key = PoolKey::new(b"private-key-fingerprint".to_vec().into_boxed_slice()).unwrap();
        let other = PoolKey::new(b"different-key-fingerprint".to_vec().into_boxed_slice()).unwrap();
        assert_ne!(key, other);
        assert_eq!(HashSet::from([key.clone(), key.clone(), other]).len(), 2);
        assert_eq!(format!("{key:?}"), "PoolKey([REDACTED])");
        let binding =
            AuthBinding::new(b"private-auth-fingerprint".to_vec().into_boxed_slice()).unwrap();
        assert_eq!(format!("{binding:?}"), "AuthBinding([REDACTED])");
        assert!(matches!(
            PoolKey::new(Box::default()),
            Err(PoolError::InvalidRequest { field: "key", .. })
        ));
        assert!(matches!(
            PoolKey::exact_token(Box::new([1]), Box::default()),
            Err(PoolError::InvalidRequest { field: "key", .. })
        ));
        assert!(matches!(
            AuthBinding::new(Box::default()),
            Err(PoolError::InvalidRequest {
                field: "auth_binding",
                ..
            })
        ));
    }

    #[test]
    fn auth_metadata_distinguishes_non_token_known_and_unknown_expiry() {
        let binding = AuthBinding::new(vec![1].into_boxed_slice()).unwrap();
        let other = AuthBinding::new(vec![2].into_boxed_slice()).unwrap();
        for expiry in [
            TokenExpiry::NonToken,
            TokenExpiry::Known(
                TokenValidity::new(Utc::now() + chrono::Duration::hours(1), Duration::ZERO)
                    .unwrap(),
            ),
            TokenExpiry::UnknownRawToken,
        ] {
            let metadata = AuthMetadata {
                binding: binding.clone(),
                expiry: expiry.clone(),
            };
            assert_eq!(metadata.expiry, expiry);
            metadata.verify_binding(&binding).unwrap();
            assert!(matches!(
                metadata.verify_binding(&other),
                Err(PoolError::IdentityMismatch)
            ));
        }
    }

    #[test]
    fn exact_token_validity_merge_keeps_independent_utc_and_monotonic_minima() {
        let now = Instant::now();
        let earlier_utc = Utc::now() + chrono::Duration::minutes(10);
        let later_utc = earlier_utc + chrono::Duration::minutes(10);
        let later_deadline = now + Duration::from_secs(1200);
        let earlier_deadline = now + Duration::from_secs(600);
        let utc_bound = TokenValidity {
            utc: earlier_utc,
            deadline: later_deadline,
        };
        let monotonic_bound = TokenValidity {
            utc: later_utc,
            deadline: earlier_deadline,
        };

        let merged = utc_bound.conservative(&monotonic_bound);
        assert_eq!(merged.utc, earlier_utc);
        assert_eq!(merged.deadline, earlier_deadline);
    }

    struct RejectingFactory(Arc<Mutex<Vec<String>>>);

    #[async_trait]
    impl ConnectionFactory for RejectingFactory {
        async fn open(
            &self,
            spec: &ConnectSpec,
            _: &CancelHandle,
        ) -> Result<OpenedConnection, OpenError> {
            self.0
                .lock()
                .unwrap()
                .push(spec.context().data_source.clone());
            Err(OpenError::Provider(Box::new(std::io::Error::other(
                "provider sentinel",
            ))))
        }
    }

    #[tokio::test]
    async fn factory_is_object_safe_and_uses_each_calls_immutable_spec() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let factory: Arc<dyn ConnectionFactory> = Arc::new(RejectingFactory(calls.clone()));
        let binding = AuthBinding::new(vec![1].into_boxed_slice()).unwrap();
        for endpoint in ["first-server", "second-server"] {
            let mut context = ClientContext::default();
            context.data_source = endpoint.into();
            let spec = ConnectSpec::new(context, binding.clone());
            assert_eq!(spec.expected_auth(), &binding);
            assert!(matches!(
                factory.open(&spec, &CancelHandle::new()).await,
                Err(OpenError::Provider(_))
            ));
        }
        assert_eq!(*calls.lock().unwrap(), ["first-server", "second-server"]);
    }

    #[tokio::test]
    async fn sql_factory_honors_cancelled_login_without_opening_a_transport() {
        let mut context = ClientContext::with_data_source("tcp:localhost,1433"); // DevSkim: ignore DS162092 -- Cancellation fixture never opens a transport.
        context.user_name = "test-user".into();
        context.password = "test-password".into();
        context.connect_retry_count = 0;
        let spec = ConnectSpec::new(
            context,
            AuthBinding::new(vec![1].into_boxed_slice()).unwrap(),
        );
        spec.validate_pool().unwrap();
        let cancel = CancelHandle::new();
        cancel.cancel();
        assert!(matches!(
            SqlConnectionFactory.open(&spec, &cancel).await,
            Err(OpenError::Tds(error))
                if matches!(*error, mssql_tds::error::Error::OperationCancelledError(_))
        ));
    }

    #[tokio::test]
    async fn exact_token_factory_accepts_only_a_frozen_exact_token_spec() {
        let mut context = ClientContext::with_data_source("tcp:localhost,1433"); // DevSkim: ignore DS162092 -- Cancellation fixture never opens a transport.
        context.connect_retry_count = 0;
        context.tds_authentication_method = TdsAuthenticationMethod::AccessToken;
        context.access_token = Some(String::from_utf8(vec![b'x'; 32]).unwrap());
        let spec = ConnectSpec::exact_token(
            context,
            AuthBinding::new(Box::new([1])).unwrap(),
            TokenExpiry::UnknownRawToken,
        );
        spec.validate_pool().unwrap();
        let cancel = CancelHandle::new();
        cancel.cancel();
        assert!(matches!(
            ExactTokenConnectionFactory.open(&spec, &cancel).await,
            Err(OpenError::Tds(error))
                if matches!(*error, mssql_tds::error::Error::OperationCancelledError(_))
        ));
        assert!(matches!(
            ExactTokenConnectionFactory
                .open(
                    &ConnectSpec::new(
                        ClientContext::default(),
                        AuthBinding::new(Box::new([1])).unwrap(),
                    ),
                    &cancel,
                )
                .await,
            Err(OpenError::Provider(_))
        ));
    }

    #[tokio::test]
    async fn exact_token_factory_reuses_frozen_token_on_physical_miss() {
        use mssql_mock_tds::MockTdsServer;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let address = server.local_addr();
        let connections = server.connection_store();
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        let token = String::from_utf8(vec![b'z'; 32]).unwrap();
        let data_source = format!("tcp:{},{}", address.ip(), address.port());
        let mut context = ClientContext::with_data_source(&data_source);
        context.connect_retry_count = 0;
        context.tds_authentication_method = TdsAuthenticationMethod::AccessToken;
        context.access_token = Some(token.clone());
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };
        let spec = ConnectSpec::exact_token(
            context,
            AuthBinding::new(Box::new([1])).unwrap(),
            TokenExpiry::UnknownRawToken,
        );
        spec.validate_pool().unwrap();
        let opened = ExactTokenConnectionFactory
            .open(&spec, &CancelHandle::new())
            .await
            .unwrap();
        opened.verify_auth(&spec, Duration::ZERO).unwrap();
        drop(opened);

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let store = connections.lock().await;
                if let Some(connection) = store.all().values().next() {
                    let matches = connection
                        .received_token_as_string()
                        .is_some_and(|received| received.as_bytes() == token.as_bytes());
                    assert!(matches);
                    break;
                }
                drop(store);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let _ = shutdown.send(());
        task.await.unwrap().unwrap();
    }

    /// An integrated login is a non-token login without transparent recovery;
    /// token metadata, or another identity's binding, cannot verify against it.
    #[test]
    fn integrated_logins_verify_only_as_non_token_logins_of_their_binding() {
        let binding = AuthBinding::new(vec![7].into_boxed_slice()).unwrap();
        let mut context = ClientContext::default();
        context.tds_authentication_method = TdsAuthenticationMethod::SSPI;
        let spec = ConnectSpec::integrated(
            context,
            binding.clone(),
            IntegratedIdentity::new("alice@EXAMPLE.LOCAL".to_string()),
        );
        let opened = |binding: &AuthBinding, expiry| {
            OpenedConnection::new(
                mssql_tds::test_client_support::tds_client_from_tokens(vec![]),
                AuthMetadata {
                    binding: binding.clone(),
                    expiry,
                },
            )
        };
        opened(&binding, TokenExpiry::NonToken)
            .verify_auth(&spec, Duration::ZERO)
            .unwrap();
        let known = TokenExpiry::Known(
            TokenValidity::new(Utc::now() + chrono::Duration::hours(1), Duration::ZERO).unwrap(),
        );
        for expiry in [known, TokenExpiry::UnknownRawToken] {
            assert!(matches!(
                opened(&binding, expiry).verify_auth(&spec, Duration::ZERO),
                Err(PoolError::InvalidRequest {
                    field: "authentication",
                    ..
                })
            ));
        }
        let other = AuthBinding::new(vec![8].into_boxed_slice()).unwrap();
        assert!(matches!(
            opened(&other, TokenExpiry::NonToken).verify_auth(&spec, Duration::ZERO),
            Err(PoolError::IdentityMismatch)
        ));
    }

    #[test]
    fn physical_open_contract_moves_the_client_by_value_and_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<OpenedConnection>();
        let _: fn(TdsClient, AuthMetadata) -> OpenedConnection = OpenedConnection::new;
        let _: fn(OpenedConnection) -> (TdsClient, AuthMetadata) = OpenedConnection::into_parts;
    }

    #[tokio::test]
    async fn opened_connection_transfers_client_state_and_auth_metadata_unchanged() {
        let mut client = mssql_tds::test_client_support::tds_client_from_tokens(vec![]);
        let connection_id = client.client_connection_id();
        client.mark_connection_dead();
        let auth = AuthMetadata {
            binding: AuthBinding::new(vec![0, 255, 0].into_boxed_slice()).unwrap(),
            expiry: TokenExpiry::Known(
                TokenValidity::new(Utc::now() + chrono::Duration::hours(1), Duration::ZERO)
                    .unwrap(),
            ),
        };
        let opened = OpenedConnection::new(client, auth.clone());
        let (client, returned_auth) = opened.into_parts();
        assert_eq!(client.client_connection_id(), connection_id);
        assert!(client.is_connection_dead());
        assert_eq!(returned_auth, auth);
        assert_ne!(returned_auth.expiry, TokenExpiry::NonToken);
    }

    #[test]
    fn opaque_fingerprints_preserve_zero_bytes_lengths_and_credential_versions() {
        let fingerprints = [vec![0], vec![0, 0], vec![0, 255], vec![0, 255, 0]];
        let mut keys = HashSet::new();
        for fingerprint in fingerprints {
            let key = PoolKey::new(fingerprint.clone().into_boxed_slice()).unwrap();
            assert!(keys.insert(key.clone()));
            assert!(!keys.insert(key));
            let binding = AuthBinding::new(fingerprint.clone().into_boxed_slice()).unwrap();
            assert_eq!(
                binding,
                AuthBinding::new(fingerprint.into_boxed_slice()).unwrap()
            );
            let mut changed = binding.0.to_vec();
            *changed.last_mut().unwrap() ^= 1;
            assert_ne!(
                binding,
                AuthBinding::new(changed.into_boxed_slice()).unwrap()
            );
        }
        assert_eq!(keys.len(), 4);
    }
}
