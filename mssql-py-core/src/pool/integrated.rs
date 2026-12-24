// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Pooled integrated (SSPI/Kerberos) authentication. The pool key names the
//! caller's identity, read before lookup; every physical login is bound to that
//! identity, so a session never serves a caller who would log in as someone else.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::CancelHandle;
use mssql_tds::error::Error as TdsError;
use mssql_tds::security::{
    IntegratedAuthConfig, IntegratedIdentity, SecurityContext, SecurityContextProvider,
    SecurityError, create_bound_security_context, create_security_context,
    current_integrated_identity,
};
use tokio::sync::Semaphore;

use super::connection::{
    AuthBinding, AuthMetadata, ConnectSpec, ConnectionFactory, OpenedConnection, TokenExpiry,
};
use super::error::{OpenError, PoolError, PoolResult};

/// At most this many identity reads run at once, process-wide. A read that
/// blocks on a stuck credential cache (KCM, keyring, LSA) keeps its blocking
/// thread after its caller gives up, and resolution precedes pool admission,
/// so nothing else bounds the replacements. Eight stuck reads leave the rest of
/// Tokio's blocking pool (512 threads by default) to other work, while healthy
/// reads finish in well under a millisecond and rarely queue.
///
/// The bound is deliberately not per pool or per identity: while eight reads
/// are stuck, every integrated acquisition in the process waits for a slot and
/// times out at `ResolveIdentity`, healthy identities included, until a read
/// returns. That head-of-line blocking is accepted because the source is
/// process-wide anyway: on Linux every read uses the default cache that the
/// process-wide `KRB5CCNAME` names, so one stuck backend stalls them all, and
/// Windows token reads are in-process and do not block.
const MAX_IDENTITY_RESOLUTIONS: usize = 8;

/// Process-wide because the blocking pool and the credential cache backend are,
/// and resolution runs before any one pool's manager is involved.
static IDENTITY_RESOLUTIONS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_IDENTITY_RESOLUTIONS)));

/// Reads the identity off the async runtime: a Kerberos credential cache read can block.
pub(crate) async fn resolve_identity() -> PoolResult<IntegratedIdentity> {
    resolve_with(&IDENTITY_RESOLUTIONS, current_integrated_identity).await
}

/// Waits for a slot before starting the read, so a caller that times out or is
/// cancelled while waiting starts nothing. The read owns its slot and frees it
/// only when it returns, not when its caller stops waiting. A failed worker is
/// an operational failure, like one that fails a login.
async fn resolve_with<F>(slots: &Arc<Semaphore>, resolve: F) -> PoolResult<IntegratedIdentity>
where
    F: FnOnce() -> Result<IntegratedIdentity, SecurityError> + Send + 'static,
{
    let slot = slots
        .clone()
        .acquire_owned()
        .await
        .map_err(|error| PoolError::Open(OpenError::Provider(Box::new(error))))?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        resolve()
    })
    .await
    .map_err(|error| PoolError::Open(OpenError::Provider(Box::new(error))))?
    .map_err(|error| PoolError::Open(OpenError::Tds(Box::new(TdsError::from(error)))))
}

/// How a login is held to the prepared identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Binding {
    /// SSPI logs in as the creating thread's identity, so it must be the one.
    Thread,
    /// GSSAPI acquires the identity's own credentials from its own cache,
    /// whatever the default cache is by then.
    Initiator,
}

type Resolve = fn() -> Result<IntegratedIdentity, SecurityError>;
type Create = fn(
    &IntegratedAuthConfig,
    Option<&IntegratedIdentity>,
    &str,
    u16,
) -> Result<Box<dyn SecurityContext>, SecurityError>;

/// The platform's context: bound to `initiator`'s credentials when given.
fn platform_context(
    config: &IntegratedAuthConfig,
    initiator: Option<&IntegratedIdentity>,
    server: &str,
    port: u16,
) -> Result<Box<dyn SecurityContext>, SecurityError> {
    match initiator {
        Some(initiator) => create_bound_security_context(config, initiator, server, port),
        None => create_security_context(config, server, port),
    }
}

/// Supplies the login's security context only for the prepared identity, and
/// records that it did, so a login that never asked for one cannot pass as bound.
struct BoundIdentity {
    identity: IntegratedIdentity,
    binding: Binding,
    resolve: Resolve,
    create: Create,
    bound: AtomicBool,
}

impl BoundIdentity {
    fn for_platform(identity: IntegratedIdentity) -> Self {
        Self {
            identity,
            binding: if cfg!(windows) {
                Binding::Thread
            } else {
                Binding::Initiator
            },
            resolve: current_integrated_identity,
            create: platform_context,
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
        let initiator = match self.binding {
            Binding::Thread => {
                if (self.resolve)()? != self.identity {
                    return Err(SecurityError::AcquireCredentialsFailed {
                        code: 0,
                        message: "the login thread's identity is not the pooled connection's"
                            .to_string(),
                    });
                }
                None
            }
            Binding::Initiator => Some(&self.identity),
        };
        let context = (self.create)(config, initiator, server, port)?;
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
        let identity = spec.integrated_identity().ok_or_else(|| {
            OpenError::Tds(Box::new(TdsError::from(SecurityError::InternalError(
                "the pooled connection has no integrated identity".to_string(),
            ))))
        })?;
        let identity = Arc::new(BoundIdentity::for_platform(identity.clone()));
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
    use std::future::Future;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};
    use std::task::{Context, Waker};
    use std::time::Duration;

    use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
    use mssql_tds::security::mock::MockSecurityContext;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    use super::super::control::AcquireControl;
    use super::super::error::AcquireStage;
    use super::*;

    thread_local! {
        // Per test thread: the provider creates contexts on the calling thread.
        static CREATED: RefCell<Vec<Option<IntegratedIdentity>>> = const { RefCell::new(Vec::new()) };
    }

    fn created() -> Vec<Option<IntegratedIdentity>> {
        CREATED.with(|created| created.borrow().clone())
    }

    fn keyed() -> IntegratedIdentity {
        IntegratedIdentity::new("alice".to_string())
            .with_credential_cache("DIR::/tmp/tickets/tkt1".to_string())
    }

    fn alice() -> Result<IntegratedIdentity, SecurityError> {
        Ok(keyed())
    }

    fn bob() -> Result<IntegratedIdentity, SecurityError> {
        Ok(IntegratedIdentity::new("bob".to_string()))
    }

    fn unreadable() -> Result<IntegratedIdentity, SecurityError> {
        Err(SecurityError::NoCredentials)
    }

    fn mock(
        _: &IntegratedAuthConfig,
        initiator: Option<&IntegratedIdentity>,
        _: &str,
        _: u16,
    ) -> Result<Box<dyn SecurityContext>, SecurityError> {
        CREATED.with(|created| created.borrow_mut().push(initiator.cloned()));
        Ok(Box::new(MockSecurityContext::single_round(vec![1])))
    }

    fn refuse(
        _: &IntegratedAuthConfig,
        _: Option<&IntegratedIdentity>,
        _: &str,
        _: u16,
    ) -> Result<Box<dyn SecurityContext>, SecurityError> {
        Err(SecurityError::NoCredentials)
    }

    fn provider(binding: Binding, resolve: Resolve, create: Create) -> BoundIdentity {
        BoundIdentity {
            identity: keyed(),
            binding,
            resolve,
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
    fn a_kerberos_login_requires_the_prepared_identity_whatever_the_default_cache() {
        // The resolver is never consulted: the credentials themselves are bound.
        let bound = provider(Binding::Initiator, unreadable, mock);
        assert!(
            bound
                .create_context(&IntegratedAuthConfig::new(), "sql", 1433)
                .is_ok()
        );
        assert!(bound.bound());
        assert_eq!(created(), [Some(keyed())]);

        let missing = provider(Binding::Initiator, unreadable, refuse);
        assert!(
            missing
                .create_context(&IntegratedAuthConfig::new(), "sql", 1433)
                .is_err()
        );
        assert!(!missing.bound());
    }

    #[tokio::test]
    async fn a_failed_identity_worker_is_an_operational_failure_not_an_internal_one() {
        fn crashes() -> Result<IntegratedIdentity, SecurityError> {
            panic!("worker-secret")
        }
        let slots = Arc::new(Semaphore::new(1));
        let error = resolve_with(&slots, crashes).await.unwrap_err();
        assert!(matches!(&error, PoolError::Open(OpenError::Provider(_))));
        assert!(!format!("{error} {error:?}").contains("worker-secret"));
        // The panicking read still returned its slot.
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(resolve_with(&slots, alice).await.unwrap(), keyed());
    }

    /// Holds identity reads until opened, counting how many ever started.
    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        opened: Condvar,
        started: AtomicUsize,
    }

    impl Gate {
        fn reader(
            self: &Arc<Self>,
        ) -> impl FnOnce() -> Result<IntegratedIdentity, SecurityError> + Send + 'static {
            let gate = self.clone();
            move || {
                gate.started.fetch_add(1, Ordering::SeqCst);
                let mut open = gate.open.lock().unwrap();
                while !*open {
                    open = gate.opened.wait(open).unwrap();
                }
                alice()
            }
        }

        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }

        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }
    }

    /// Opens the gate however the test ends, so a failed assertion cannot
    /// leave reads blocking the runtime's shutdown.
    struct OpenOnDrop(Arc<Gate>);

    impl Drop for OpenOnDrop {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    fn control(timeout: Duration, cancel: CancellationToken) -> AcquireControl {
        AcquireControl::from_timeout(Instant::now(), timeout, cancel).unwrap()
    }

    async fn eventually(condition: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the condition holds eventually");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_timeouts_cannot_start_more_identity_reads_than_the_bound() {
        const BOUND: usize = 2;
        let slots = Arc::new(Semaphore::new(BOUND));
        let gate = Arc::new(Gate::default());
        let _release = OpenOnDrop(gate.clone());
        for _ in 0..4 * BOUND {
            let control = control(Duration::from_millis(20), CancellationToken::new());
            assert!(matches!(
                control
                    .run(
                        AcquireStage::ResolveIdentity,
                        resolve_with(&slots, gate.reader()),
                    )
                    .await,
                Err(PoolError::AcquireTimeout {
                    stage: AcquireStage::ResolveIdentity
                })
            ));
        }
        eventually(|| gate.started() >= BOUND).await;
        // The callers gave up, but their reads are stuck and still hold every slot.
        assert_eq!(gate.started(), BOUND);
        assert_eq!(slots.available_permits(), 0);

        gate.open();
        eventually(|| slots.available_permits() == BOUND).await;
        // Callers that timed out waiting for a slot never started a read later.
        assert_eq!(gate.started(), BOUND);
        assert_eq!(resolve_with(&slots, gate.reader()).await.unwrap(), keyed());
        assert_eq!(gate.started(), BOUND + 1);
        assert_eq!(slots.available_permits(), BOUND);
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_waiting_for_a_slot_times_out_or_cancels_without_starting_a_read() {
        let slots = Arc::new(Semaphore::new(1));
        let held = slots.clone().acquire_owned().await.unwrap();
        let gate = Arc::new(Gate::default());
        gate.open();

        let timed = control(Duration::from_secs(1), CancellationToken::new());
        assert!(matches!(
            timed
                .run(
                    AcquireStage::ResolveIdentity,
                    resolve_with(&slots, gate.reader()),
                )
                .await,
            Err(PoolError::AcquireTimeout {
                stage: AcquireStage::ResolveIdentity
            })
        ));
        assert_eq!(Instant::now(), timed.deadline());

        let token = CancellationToken::new();
        let cancelled = control(Duration::from_secs(10), token.clone());
        let mut waiting = Box::pin(cancelled.run(
            AcquireStage::ResolveIdentity,
            resolve_with(&slots, gate.reader()),
        ));
        assert!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        token.cancel();
        assert!(matches!(waiting.await, Err(PoolError::Cancelled)));
        assert_eq!(gate.started(), 0);

        drop(held);
        assert_eq!(resolve_with(&slots, gate.reader()).await.unwrap(), keyed());
        assert_eq!(gate.started(), 1);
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
        let spec = ConnectSpec::integrated(ClientContext::default(), expected.clone(), keyed());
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
            keyed(),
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
                context.security_context_provider =
                    Some(Arc::new(BoundIdentity::for_platform(keyed())))
            },
            |context| context.tds_authentication_method = TdsAuthenticationMethod::Password,
        ] {
            assert!(integrated_spec(edit).validate_pool().is_err());
        }
        let empty = ConnectSpec::integrated(
            sspi_context(),
            AuthBinding::new(Box::new(*b"prepared")).unwrap(),
            IntegratedIdentity::new(String::new()),
        );
        assert!(empty.validate_pool().is_err());
    }

    #[test]
    fn the_platform_binding_matches_how_its_context_logs_in() {
        let identity = BoundIdentity::for_platform(keyed());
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
