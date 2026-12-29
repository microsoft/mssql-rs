// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Correlation shared by synchronous driver boundaries and their TDS work.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use uuid::Uuid;

static ENABLED: AtomicBool = AtomicBool::new(false);
static NEXT_OBJECT: AtomicU64 = AtomicU64::new(1);

pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn next_object_id() -> u64 {
    NEXT_OBJECT.fetch_add(1, Ordering::Relaxed)
}

/// All payload accesses are atomic. The sequence makes the two words one
/// coherent snapshot; SeqCst prevents either payload read crossing the checks.
/// Writers hold the odd sequence only across atomic stores, never logging,
/// allocating, calling user code, or awaiting.
#[derive(Debug, Default)]
struct AtomicGuid {
    sequence: AtomicU64,
    high: AtomicU64,
    low: AtomicU64,
}

impl AtomicGuid {
    fn load(&self) -> Option<Uuid> {
        loop {
            let before = self.sequence.load(Ordering::SeqCst);
            if before & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let high = self.high.load(Ordering::SeqCst);
            let low = self.low.load(Ordering::SeqCst);
            if before == self.sequence.load(Ordering::SeqCst) {
                let id = Uuid::from_u64_pair(high, low);
                return (!id.is_nil()).then_some(id);
            }
        }
    }

    fn store(&self, id: Option<Uuid>) {
        let (high, low) = id.unwrap_or(Uuid::nil()).as_u64_pair();
        let sequence = loop {
            let sequence = self.sequence.load(Ordering::SeqCst);
            if sequence & 1 == 0
                && self
                    .sequence
                    .compare_exchange(
                        sequence,
                        sequence.wrapping_add(1),
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
            {
                break sequence;
            }
            std::hint::spin_loop();
        };
        self.high.store(high, Ordering::SeqCst);
        self.low.store(low, Ordering::SeqCst);
        self.sequence
            .store(sequence.wrapping_add(2), Ordering::SeqCst);
    }
}

#[derive(Debug)]
pub struct ConnectionTrace {
    id: u64,
    current: AtomicGuid,
    established: AtomicGuid,
}

impl Default for ConnectionTrace {
    fn default() -> Self {
        Self {
            id: next_object_id(),
            current: AtomicGuid::default(),
            established: AtomicGuid::default(),
        }
    }
}

impl ConnectionTrace {
    /// A new transport has no wire GUID until PRELOGIN. Retain the established
    /// identity separately so a failed recovery does not replace the getter.
    pub fn begin_transport_attempt(&self) {
        self.set_current(None);
    }

    pub fn begin_attempt(&self, id: Uuid) {
        let previous = self.current.load().or_else(|| self.established.load());
        self.set_current(Some(id));
        tracing::debug!(?previous, client_connection_id = %id, "Starting connection attempt");
    }

    fn set_current(&self, id: Option<Uuid>) {
        self.current.store(id);
        if enabled() {
            let _ = CURRENT.try_with(|current| {
                let mut context = current.borrow_mut();
                if context
                    .connection
                    .as_ref()
                    .is_some_and(|connection| connection.id == self.id)
                {
                    context.fallback_id = id;
                    context.follow_connection = true;
                }
            });
        }
    }

    pub fn establish(&self, id: Uuid) {
        self.current.store(Some(id));
        self.established.store(Some(id));
    }

    pub fn client_connection_id(&self) -> Option<Uuid> {
        self.established.load()
    }

    pub fn clear(&self) {
        self.current.store(None);
        self.established.store(None);
    }
}

#[derive(Debug)]
pub struct StatementTrace {
    id: u64,
    next_execution: AtomicU64,
    active_execution: AtomicU64,
}

impl Default for StatementTrace {
    fn default() -> Self {
        Self {
            id: next_object_id(),
            next_execution: AtomicU64::new(1),
            active_execution: AtomicU64::new(0),
        }
    }
}

impl StatementTrace {
    /// Invalidates future continuations without changing existing scopes or
    /// reusing the sequence number when the next command executes.
    pub fn clear_execution(&self) {
        self.active_execution.store(0, Ordering::Relaxed);
    }

    /// Snapshot the operation admitted by the caller's cancellation lock. A
    /// starter uses its reserved ID before it accepts the execution claim;
    /// continuations refresh their ID after waiting for a previous call.
    pub fn operation_execution(&self) -> Option<u64> {
        CURRENT
            .try_with(|current| {
                let mut context = current.borrow_mut();
                if context
                    .statement
                    .as_ref()
                    .is_none_or(|statement| statement.id != self.id)
                {
                    return self.last_execution();
                }
                if !context.new_execution {
                    context.execution = self.active_execution.load(Ordering::Relaxed);
                }
                (context.execution != 0).then_some(context.execution)
            })
            .unwrap_or_else(|_| self.last_execution())
    }

    pub fn last_execution(&self) -> Option<u64> {
        let execution = self.active_execution.load(Ordering::Relaxed);
        (execution != 0).then_some(execution)
    }

    /// Bind the current cancel scope to the operation selected under the
    /// cancellation lock without publishing it as an accepted execution.
    pub fn correlate_cancellation(&self, execution: Option<u64>) {
        let _ = CURRENT.try_with(|current| {
            let mut context = current.borrow_mut();
            if context
                .statement
                .as_ref()
                .is_some_and(|statement| statement.id == self.id)
            {
                context.execution = execution.unwrap_or(0);
                context.new_execution = false;
            }
        });
    }
}

#[derive(Clone, Debug, Default)]
pub struct Context {
    connection: Option<Arc<ConnectionTrace>>,
    statement: Option<Arc<StatementTrace>>,
    execution: u64,
    new_execution: bool,
    fallback_id: Option<Uuid>,
    follow_connection: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub dbc: Option<u64>,
    pub cid: Option<Uuid>,
    pub stmt: Option<u64>,
    pub exec: Option<u64>,
}

// A host can call into the driver after the C runtime has destroyed the calling
// thread's thread-locals: glibc's `exit` runs `__call_tls_dtors` before the
// `atexit` handlers and C++ static destructors that free a host's ENV (glibc
// 2.35 `stdlib/exit.c`). Every access therefore uses `try_with` and degrades to
// "no context" rather than panicking at the FFI boundary (AB#50473).
thread_local! {
    static CURRENT: RefCell<Context> = RefCell::new(Context::default());
}

impl Context {
    pub fn connection(connection: Arc<ConnectionTrace>) -> Self {
        let fallback_id = connection.current.load();
        Self {
            connection: Some(connection),
            fallback_id,
            follow_connection: true,
            ..Self::default()
        }
    }

    pub fn statement(mut self, statement: Arc<StatementTrace>, new_execution: bool) -> Self {
        self.execution = if new_execution {
            statement.next_execution.fetch_add(1, Ordering::Relaxed)
        } else {
            statement.active_execution.load(Ordering::Relaxed)
        };
        self.statement = Some(statement);
        self.new_execution = new_execution;
        self
    }

    pub fn pending_connection(mut self) -> Self {
        self.fallback_id = None;
        self.follow_connection = false;
        self
    }

    pub fn without_execution(mut self) -> Self {
        self.execution = 0;
        self.new_execution = false;
        self
    }

    pub fn capture() -> Self {
        if enabled() {
            CURRENT
                .try_with(|current| {
                    let current = current.borrow();
                    let mut captured = current.clone();
                    captured.fallback_id = current.snapshot().cid;
                    captured.follow_connection = false;
                    captured
                })
                .unwrap_or_default()
        } else {
            Self::default()
        }
    }

    pub fn enter(self) -> Guard {
        Guard {
            previous: CURRENT.try_with(|current| current.replace(self)).ok(),
            not_send: PhantomData,
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            dbc: self.connection.as_ref().map(|connection| connection.id),
            cid: if self.follow_connection {
                self.connection
                    .as_ref()
                    .and_then(|connection| connection.current.load())
                    .or(self.fallback_id)
            } else {
                self.fallback_id
            },
            stmt: self.statement.as_ref().map(|statement| statement.id),
            exec: (self.execution != 0).then_some(self.execution),
        }
    }
}

/// A synchronous scope: never move it to another thread or hold it across an
/// independently scheduled async task. Worker closures capture and enter their
/// own context instead. A scope entered after thread-local teardown is inert.
pub struct Guard {
    previous: Option<Context>,
    not_send: PhantomData<Rc<()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            let _ = CURRENT.try_with(|current| {
                current.replace(previous);
            });
        }
    }
}

pub fn snapshot() -> Snapshot {
    CURRENT
        .try_with(|current| current.borrow().snapshot())
        .unwrap_or_default()
}

/// Called only after the statement accepts a new execution. A rejected
/// concurrent execution must not relabel the active request's later fetches.
pub fn activate_execution() {
    if enabled() {
        let _ = CURRENT.try_with(|current| {
            let context = current.borrow();
            if context.new_execution
                && let Some(statement) = &context.statement
            {
                statement
                    .active_execution
                    .store(context.execution, Ordering::Relaxed);
            }
        });
    }
}

pub fn propagate<F, R>(work: F) -> impl FnOnce() -> R + Send + 'static
where
    F: FnOnce() -> R + Send + 'static,
{
    let context = enabled().then(Context::capture);
    move || {
        let _guard = context.map(Context::enter);
        work()
    }
}

/// Captures the caller's context for an independently scheduled future.
/// Enters only while polling, preserving changes between polls without leaving
/// connection identity installed on an idle executor thread.
pub fn propagate_future<F: std::future::Future>(
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    let mut context = enabled().then(Context::capture);
    async move {
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(move |cx| {
            let Some(context) = context.as_mut() else {
                return future.as_mut().poll(cx);
            };
            let scope = std::mem::take(context).enter();
            let result = future.as_mut().poll(cx);
            *context = CURRENT.try_with(RefCell::take).unwrap_or_default();
            drop(scope);
            result
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_propagation_does_not_capture_context() {
        const CHILD: &str = "MSSQL_TDS_DISABLED_PROPAGATION_CHILD";
        // Sibling tests may have irreversibly enabled tracing in this process.
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "trace_context::tests::disabled_propagation_does_not_capture_context",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "disabled-mode subprocess failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        assert!(!enabled());
        let _scope = Context::connection(Arc::default()).enter();
        assert!(Context::capture().snapshot().dbc.is_none());
        let work = propagate(snapshot);
        assert_eq!(
            std::thread::spawn(work).join().unwrap(),
            Snapshot::default()
        );
        let future = propagate_future(async { snapshot() });
        assert_eq!(
            std::thread::spawn(|| futures::executor::block_on(future))
                .join()
                .unwrap(),
            Snapshot::default()
        );
    }

    #[test]
    fn propagated_future_restores_each_worker_and_keeps_updates_across_polls() {
        use std::future::{Future, poll_fn};
        use std::task::{Context as TaskContext, Poll, Waker};

        enable();
        let connection = Arc::new(ConnectionTrace::default());
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        connection.establish(first);
        let (mut future, expected) = {
            let _scope = Context::connection(Arc::clone(&connection)).enter();
            let expected = snapshot();
            let mut polls = 0;
            let future = propagate_future(poll_fn(move |_| {
                polls += 1;
                assert_eq!(snapshot().dbc, expected.dbc);
                match polls {
                    1 => {
                        assert_eq!(snapshot().cid, Some(first));
                        connection.begin_attempt(second);
                        Poll::Pending
                    }
                    2 => {
                        assert_eq!(snapshot().cid, Some(second));
                        Poll::Ready(snapshot())
                    }
                    _ => panic!("future polled after completion"),
                }
            }));
            (Box::pin(future), expected)
        };
        future = std::thread::spawn(move || {
            let _worker = Context::connection(Arc::default()).enter();
            let worker = snapshot();
            assert!(
                future
                    .as_mut()
                    .poll(&mut TaskContext::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert_eq!(snapshot(), worker);
            future
        })
        .join()
        .unwrap();
        let result = std::thread::spawn(move || {
            let result = future
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop()));
            assert_eq!(snapshot(), Snapshot::default());
            result
        })
        .join()
        .unwrap();
        assert_eq!(
            result,
            Poll::Ready(Snapshot {
                cid: Some(second),
                ..expected
            })
        );
        assert_eq!(snapshot(), Snapshot::default());
    }

    #[test]
    fn propagated_future_restores_context_when_poll_panics() {
        use std::future::Future;
        use std::task::{Context as TaskContext, Waker};

        enable();
        let mut future = {
            let _scope = Context::connection(Arc::default()).enter();
            Box::pin(propagate_future(async {
                assert!(snapshot().dbc.is_some());
                panic!("poll failed");
            }))
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            future
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop()))
        }));
        assert!(result.is_err());
        assert_eq!(snapshot(), Snapshot::default());
    }

    #[test]
    fn guid_snapshots_never_mix_writers() {
        let guid = Arc::new(AtomicGuid::default());
        let first = Uuid::from_u64_pair(1, 11);
        let second = Uuid::from_u64_pair(2, 22);
        std::thread::scope(|scope| {
            for id in [first, second] {
                let guid = Arc::clone(&guid);
                scope.spawn(move || {
                    for _ in 0..10_000 {
                        guid.store(Some(id));
                    }
                });
            }
            for _ in 0..20_000 {
                assert!(guid.load().is_none_or(|id| id == first || id == second));
            }
        });
    }

    #[test]
    fn scopes_restore_and_follow_reconnects() {
        let connection = Arc::new(ConnectionTrace::default());
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        connection.establish(first);
        let _scope = Context::connection(Arc::clone(&connection)).enter();
        assert_eq!(snapshot().cid, Some(first));
        {
            let _nested = Context::default().enter();
            assert_eq!(snapshot(), Snapshot::default());
        }

        connection.begin_attempt(second);
        assert_eq!(snapshot().cid, Some(second));
        assert_eq!(connection.client_connection_id(), Some(first));
        connection.establish(second);
        assert_eq!(connection.client_connection_id(), Some(second));
    }

    #[test]
    fn connect_does_not_inherit_a_previous_attempt_id() {
        enable();
        let connection = Arc::new(ConnectionTrace::default());
        connection.establish(Uuid::new_v4());
        let _scope = Context::connection(Arc::clone(&connection))
            .pending_connection()
            .enter();
        connection.clear();
        assert_eq!(snapshot().cid, None);
        let id = Uuid::new_v4();
        connection.begin_attempt(id);
        assert_eq!(snapshot().cid, Some(id));
        assert_eq!(connection.client_connection_id(), None);
    }

    #[test]
    fn pending_transport_clears_stale_log_identity_but_keeps_established_identity() {
        enable();
        let connection = Arc::new(ConnectionTrace::default());
        let original = Uuid::new_v4();
        connection.establish(original);
        let _scope = Context::connection(Arc::clone(&connection)).enter();
        let old_worker = Context::capture();
        let original_dbc = snapshot().dbc;

        for _ in 0..2 {
            connection.begin_transport_attempt();
            assert_eq!(snapshot().dbc, original_dbc);
            assert_eq!(snapshot().cid, None);
            assert_eq!(connection.client_connection_id(), Some(original));
            {
                let _worker = old_worker.clone().enter();
                assert_eq!(snapshot().cid, Some(original));
            }
            let next = Uuid::new_v4();
            connection.begin_attempt(next);
            assert_eq!(snapshot().cid, Some(next));
            assert_eq!(connection.client_connection_id(), Some(original));
        }
        let recovered = snapshot().cid.unwrap();
        connection.establish(recovered);
        assert_eq!(connection.client_connection_id(), Some(recovered));
    }

    #[test]
    fn worker_context_does_not_leak() {
        enable();
        let connection = Arc::new(ConnectionTrace::default());
        let id = Uuid::new_v4();
        connection.establish(id);
        let captured = {
            let _scope = Context::connection(Arc::clone(&connection)).enter();
            propagate(snapshot)
        };
        connection.begin_attempt(Uuid::new_v4());
        assert_eq!(snapshot(), Snapshot::default());
        let result = std::thread::spawn(move || {
            assert_eq!(captured().cid, Some(id));
            assert_eq!(snapshot(), Snapshot::default());
        });
        result.join().unwrap();
    }

    #[test]
    fn operation_correlation_uses_reserved_or_latest_accepted_execution() {
        enable();
        let statement = Arc::new(StatementTrace::default());
        let continuation = Context::default().statement(Arc::clone(&statement), false);
        {
            let _starter = Context::default()
                .statement(Arc::clone(&statement), true)
                .enter();
            assert_eq!(statement.operation_execution(), Some(1));
            assert_eq!(statement.last_execution(), None);
            activate_execution();
        }
        {
            let _continuation = continuation.enter();
            assert_eq!(snapshot().exec, None);
            assert_eq!(statement.operation_execution(), Some(1));
            assert_eq!(snapshot().exec, Some(1));
        }
        assert_eq!(statement.operation_execution(), Some(1));
        let _other = Context::default().statement(Arc::default(), true).enter();
        let other = snapshot();
        statement.correlate_cancellation(Some(99));
        assert_eq!(snapshot(), other);
        assert_eq!(statement.operation_execution(), Some(1));
        assert_eq!(snapshot(), other);
    }

    #[test]
    fn clearing_execution_preserves_existing_scope_and_sequence() {
        enable();
        let statement = Arc::new(StatementTrace::default());
        {
            let _scope = Context::default()
                .statement(Arc::clone(&statement), true)
                .enter();
            activate_execution();
            statement.clear_execution();
            assert_eq!(snapshot().exec, Some(1));
        }
        {
            let _scope = Context::default()
                .statement(Arc::clone(&statement), false)
                .enter();
            assert_eq!(snapshot().exec, None);
        }
        let _scope = Context::default().statement(statement, true).enter();
        activate_execution();
        assert_eq!(snapshot().exec, Some(2));
    }

    #[test]
    fn rejected_execution_does_not_replace_active_execution() {
        enable();
        let statement = Arc::new(StatementTrace::default());
        {
            let _scope = Context::default()
                .statement(Arc::clone(&statement), true)
                .enter();
            activate_execution();
            assert_eq!(snapshot().exec, Some(1));
            {
                let _rejected = Context::default()
                    .statement(Arc::clone(&statement), true)
                    .enter();
                assert_eq!(snapshot().exec, Some(2));
            }
            assert_eq!(snapshot().exec, Some(1));
        }
        let _fetch = Context::default().statement(statement, false).enter();
        assert_eq!(snapshot().exec, Some(1));
    }

    struct LateHook(Option<Box<dyn FnOnce()>>);

    impl Drop for LateHook {
        fn drop(&mut self) {
            if let Some(hook) = self.0.take() {
                hook();
            }
        }
    }

    thread_local! {
        static LATE_HOOK: RefCell<LateHook> = const { RefCell::new(LateHook(None)) };
    }

    /// Runs the closure `live` returns from a thread-local destructor registered
    /// before `live` touches `CURRENT`. Destructors run in reverse registration
    /// order, so `CURRENT` is already destroyed when it runs.
    fn after_thread_teardown(live: impl FnOnce() -> Box<dyn FnOnce()> + Send + 'static) -> bool {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            LATE_HOOK.with(|_| ());
            let late = live();
            LATE_HOOK.with(|hook| {
                hook.borrow_mut().0 = Some(Box::new(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(late));
                    let _ = sender.send(outcome.is_ok());
                }));
            });
        })
        .join()
        .unwrap();
        receiver.recv().unwrap()
    }

    #[test]
    fn correlation_after_thread_teardown_degrades_to_no_context() {
        use std::future::Future;
        use std::task::{Context as TaskContext, Poll, Waker};

        enable();
        let completed = after_thread_teardown(|| {
            let connection = Arc::new(ConnectionTrace::default());
            let statement = Arc::new(StatementTrace::default());
            let outer = Context::connection(Arc::clone(&connection)).enter();
            {
                let _scope = Context::connection(Arc::clone(&connection))
                    .statement(Arc::clone(&statement), true)
                    .enter();
                activate_execution();
            }
            assert_eq!(statement.last_execution(), Some(1));
            Box::new(move || {
                assert!(CURRENT.try_with(|_| ()).is_err());
                assert_eq!(snapshot(), Snapshot::default());
                assert_eq!(Context::capture().snapshot(), Snapshot::default());
                let scope = Context::connection(Arc::clone(&connection))
                    .statement(Arc::clone(&statement), true)
                    .enter();
                activate_execution();
                assert_eq!(statement.operation_execution(), Some(1));
                statement.correlate_cancellation(None);
                let id = Uuid::new_v4();
                connection.begin_attempt(id);
                assert_eq!(connection.current.load(), Some(id));
                drop(scope);
                drop(outer);
                assert_eq!(propagate(snapshot)(), Snapshot::default());
                let mut future = Box::pin(propagate_future(async { snapshot() }));
                assert_eq!(
                    future
                        .as_mut()
                        .poll(&mut TaskContext::from_waker(Waker::noop())),
                    Poll::Ready(Snapshot::default())
                );
            })
        });
        assert!(completed);
    }
}
