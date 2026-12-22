// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Pooled integrated (SSPI/Kerberos) authentication. The pool key names the
//! caller's identity, read before lookup; every physical login is bound to that
//! identity, so a session never serves a caller who would log in as someone else.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::CancelHandle;
use mssql_tds::error::Error as TdsError;
use mssql_tds::security::{
    IntegratedAuthConfig, IntegratedIdentity, SecurityContext, SecurityContextProvider,
    SecurityError, create_security_context, current_credential_cache, current_integrated_identity,
};

use super::connection::{
    AuthBinding, AuthMetadata, ConnectSpec, ConnectionFactory, OpenedConnection, TokenExpiry,
};
use super::error::{OpenError, PoolError, PoolResult};

/// Reads the identity off the async runtime: a Kerberos credential cache read can block.
pub(crate) async fn resolve_identity() -> PoolResult<IntegratedIdentity> {
    tokio::task::spawn_blocking(current_integrated_identity)
        .await
        .map_err(|_| PoolError::Internal {
            reason: "integrated identity lookup failed",
        })?
        .map_err(|error| PoolError::Open(OpenError::Tds(Box::new(TdsError::from(error)))))
}

/// How a login is held to the prepared identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Binding {
    /// SSPI logs in as the creating thread's identity, so it must be the one.
    Thread,
    /// GSSAPI acquires the principal's own credentials from the keyed cache,
    /// never the cache default's.
    Initiator,
}

type Resolve = fn() -> Result<IntegratedIdentity, SecurityError>;
type Cache = fn() -> String;
type Create =
    fn(&IntegratedAuthConfig, &str, u16) -> Result<Box<dyn SecurityContext>, SecurityError>;

/// Supplies the login's security context only for the prepared identity, and
/// records that it did, so a login that never asked for one cannot pass as bound.
struct BoundIdentity {
    principal: String,
    credential_cache: String,
    binding: Binding,
    resolve: Resolve,
    cache: Cache,
    create: Create,
    bound: AtomicBool,
}

impl BoundIdentity {
    fn for_platform(principal: String, credential_cache: String) -> Self {
        Self {
            principal,
            credential_cache,
            binding: if cfg!(windows) {
                Binding::Thread
            } else {
                Binding::Initiator
            },
            resolve: current_integrated_identity,
            cache: current_credential_cache,
            create: create_security_context,
            bound: AtomicBool::new(false),
        }
    }

    fn bound(&self) -> bool {
        self.bound.load(Ordering::SeqCst)
    }
}

impl SecurityContextProvider for BoundIdentity {
    fn create_context(
        &self,
        config: &IntegratedAuthConfig,
        server: &str,
        port: u16,
    ) -> Result<Box<dyn SecurityContext>, SecurityError> {
        let config = match self.binding {
            Binding::Thread => {
                if (self.resolve)()?.principal() != self.principal {
                    return Err(SecurityError::AcquireCredentialsFailed {
                        code: 0,
                        message: "the login thread's identity is not the pooled connection's"
                            .to_string(),
                    });
                }
                config.clone()
            }
            Binding::Initiator => {
                if (self.cache)() != self.credential_cache {
                    return Err(SecurityError::AcquireCredentialsFailed {
                        code: 0,
                        message: "the credential cache is not the pooled connection's".to_string(),
                    });
                }
                config.clone().with_initiator(self.principal.clone())
            }
        };
        let context = (self.create)(&config, server, port)?;
        self.bound.store(true, Ordering::SeqCst);
        Ok(context)
    }

    fn requested_package(&self, config: &IntegratedAuthConfig) -> Option<String> {
        Some(
            match self.binding {
                Binding::Thread => config.security_package.display_name(),
                Binding::Initiator => "Kerberos",
            }
            .to_string(),
        )
    }
}

/// Opens an integrated login bound to the specification's prepared identity.
pub(crate) struct IntegratedConnectionFactory;

#[async_trait]
impl ConnectionFactory for IntegratedConnectionFactory {
    async fn open(
        &self,
        spec: &ConnectSpec,
        cancel: &CancelHandle,
    ) -> Result<OpenedConnection, OpenError> {
        let principal = spec.integrated_principal().ok_or_else(|| {
            OpenError::Tds(Box::new(TdsError::from(SecurityError::InternalError(
                "the pooled connection has no integrated identity".to_string(),
            ))))
        })?;
        let identity = Arc::new(BoundIdentity::for_platform(
            principal.to_owned(),
            spec.integrated_credential_cache().to_owned(),
        ));
        open_bound(spec, cancel, identity).await
    }
}

async fn open_bound(
    spec: &ConnectSpec,
    cancel: &CancelHandle,
    identity: Arc<BoundIdentity>,
) -> Result<OpenedConnection, OpenError> {
    let mut context = spec.context().clone();
    context.security_context_provider = Some(identity.clone());
    let client = TdsConnectionProvider {}
        .create_client(context, &spec.context().data_source, Some(cancel))
        .await
        .map_err(|error| OpenError::Tds(Box::new(error)))?;
    Ok(OpenedConnection::new(
        client,
        AuthMetadata {
            binding: login_binding(spec, &identity),
            expiry: TokenExpiry::NonToken,
        },
    ))
}

/// The expected binding only once the login created its context through the
/// bound provider; otherwise one that fails verification, so the client is discarded.
fn login_binding(spec: &ConnectSpec, identity: &BoundIdentity) -> AuthBinding {
    if identity.bound() {
        spec.expected_auth().clone()
    } else {
        unbound()
    }
}

fn unbound() -> AuthBinding {
    AuthBinding::new(Box::new(*b"unbound-integrated-login"))
        .expect("a non-empty binding is always valid")
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
    use mssql_tds::security::mock::MockSecurityContext;

    use super::*;

    thread_local! {
        // Per test thread: the provider creates contexts on the calling thread.
        static CREATED: RefCell<Vec<Option<String>>> = const { RefCell::new(Vec::new()) };
    }

    fn created() -> Vec<Option<String>> {
        CREATED.with(|created| created.borrow().clone())
    }

    fn keyed_cache() -> String {
        "FILE:/tmp/keyed".to_string()
    }

    fn switched_cache() -> String {
        "FILE:/tmp/switched".to_string()
    }

    fn alice() -> Result<IntegratedIdentity, SecurityError> {
        Ok(IntegratedIdentity::new("alice".to_string()))
    }

    fn bob() -> Result<IntegratedIdentity, SecurityError> {
        Ok(IntegratedIdentity::new("bob".to_string()))
    }

    fn unreadable() -> Result<IntegratedIdentity, SecurityError> {
        Err(SecurityError::NoCredentials)
    }

    fn mock(
        config: &IntegratedAuthConfig,
        _: &str,
        _: u16,
    ) -> Result<Box<dyn SecurityContext>, SecurityError> {
        CREATED.with(|created| created.borrow_mut().push(config.initiator.clone()));
        Ok(Box::new(MockSecurityContext::single_round(vec![1])))
    }

    fn refuse(
        _: &IntegratedAuthConfig,
        _: &str,
        _: u16,
    ) -> Result<Box<dyn SecurityContext>, SecurityError> {
        Err(SecurityError::NoCredentials)
    }

    fn provider(binding: Binding, resolve: Resolve, create: Create) -> BoundIdentity {
        BoundIdentity {
            principal: "alice".to_string(),
            credential_cache: keyed_cache(),
            binding,
            resolve,
            cache: keyed_cache,
            create,
            bound: AtomicBool::new(false),
        }
    }

    #[test]
    fn a_thread_bound_login_proceeds_only_as_the_prepared_identity() {
        let same = provider(Binding::Thread, alice, mock);
        assert!(
            same.create_context(&IntegratedAuthConfig::new(), "sql", 1433)
                .is_ok()
        );
        assert!(same.bound());

        let other = provider(Binding::Thread, bob, mock);
        let Err(SecurityError::AcquireCredentialsFailed { message, .. }) =
            other.create_context(&IntegratedAuthConfig::new(), "sql", 1433)
        else {
            panic!("another identity must not log in for this key");
        };
        assert!(!message.contains("alice") && !message.contains("bob"));
        assert!(!other.bound());

        let unknown = provider(Binding::Thread, unreadable, mock);
        assert!(
            unknown
                .create_context(&IntegratedAuthConfig::new(), "sql", 1433)
                .is_err()
        );
        assert!(!unknown.bound());
    }

    #[test]
    fn a_kerberos_login_requires_the_prepared_principal_whatever_the_cache_default() {
        // The resolver is never consulted: the credentials themselves are bound.
        let bound = provider(Binding::Initiator, unreadable, mock);
        assert!(
            bound
                .create_context(&IntegratedAuthConfig::new(), "sql", 1433)
                .is_ok()
        );
        assert!(bound.bound());
        assert_eq!(created(), [Some("alice".to_string())]);

        let missing = provider(Binding::Initiator, unreadable, refuse);
        assert!(
            missing
                .create_context(&IntegratedAuthConfig::new(), "sql", 1433)
                .is_err()
        );
        assert!(!missing.bound());

        let switched = BoundIdentity {
            cache: switched_cache,
            ..provider(Binding::Initiator, unreadable, mock)
        };
        let Err(SecurityError::AcquireCredentialsFailed { message, .. }) =
            switched.create_context(&IntegratedAuthConfig::new(), "sql", 1433)
        else {
            panic!("another credential cache must not log in for this key");
        };
        assert!(!message.contains("tmp"));
        assert!(!switched.bound());
        assert_eq!(created(), [Some("alice".to_string())]);
    }

    #[test]
    fn the_requested_package_matches_the_platform_context() {
        let config = IntegratedAuthConfig::new();
        assert_eq!(
            provider(Binding::Thread, alice, mock).requested_package(&config),
            Some("Negotiate".to_string())
        );
        assert_eq!(
            provider(Binding::Initiator, alice, mock).requested_package(&config),
            Some("Kerberos".to_string())
        );
    }

    #[test]
    fn an_unbound_login_cannot_verify_as_the_prepared_binding() {
        let expected = AuthBinding::new(Box::new(*b"prepared")).unwrap();
        let spec = ConnectSpec::integrated(
            ClientContext::default(),
            expected.clone(),
            "alice".to_string(),
            keyed_cache(),
        );
        let identity = provider(Binding::Initiator, alice, mock);
        let unbound = AuthMetadata {
            binding: login_binding(&spec, &identity),
            expiry: TokenExpiry::NonToken,
        };
        assert!(matches!(
            unbound.verify_binding(&expected),
            Err(PoolError::IdentityMismatch)
        ));
        identity
            .create_context(&IntegratedAuthConfig::new(), "sql", 1433)
            .unwrap();
        let bound = AuthMetadata {
            binding: login_binding(&spec, &identity),
            expiry: TokenExpiry::NonToken,
        };
        assert!(bound.verify_binding(&expected).is_ok());
    }

    fn sspi_context() -> ClientContext {
        let mut context = ClientContext::default();
        context.tds_authentication_method = TdsAuthenticationMethod::SSPI;
        context
    }

    fn integrated_spec(edit: impl FnOnce(&mut ClientContext)) -> ConnectSpec {
        let mut context = sspi_context();
        edit(&mut context);
        ConnectSpec::integrated(
            context,
            AuthBinding::new(Box::new(*b"prepared")).unwrap(),
            "alice".to_string(),
            keyed_cache(),
        )
    }

    #[test]
    fn pooled_integrated_specs_carry_no_credentials_of_their_own() {
        assert!(integrated_spec(|_| {}).validate_pool().is_ok());
        for edit in [
            (|context: &mut ClientContext| context.user_name = "someone".to_string())
                as fn(&mut ClientContext),
            |context| context.password = "secret".to_string(),
            |context| context.access_token = Some("token".to_string()),
            |context| {
                context.security_context_provider = Some(Arc::new(BoundIdentity::for_platform(
                    "alice".to_string(),
                    keyed_cache(),
                )))
            },
            |context| context.tds_authentication_method = TdsAuthenticationMethod::Password,
        ] {
            assert!(integrated_spec(edit).validate_pool().is_err());
        }
        let empty = ConnectSpec::integrated(
            sspi_context(),
            AuthBinding::new(Box::new(*b"prepared")).unwrap(),
            String::new(),
            keyed_cache(),
        );
        assert!(empty.validate_pool().is_err());
    }

    #[test]
    fn the_platform_binding_matches_how_its_context_logs_in() {
        let identity = BoundIdentity::for_platform("alice".to_string(), keyed_cache());
        assert_eq!(
            identity.binding,
            if cfg!(windows) {
                Binding::Thread
            } else {
                Binding::Initiator
            }
        );
        assert!(!identity.bound());
    }
}
