// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::c_void;
use std::io;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex};

use tokio::runtime::Runtime;
use tracing::{debug, error};

use super::{HandleType, HasObjectType};
use crate::api::odbc_types::{SQL_OV_ODBC3, SQL_OV_ODBC3_80};
use crate::error::{DiagRecord, DiagRecords, HasDiagnostics};

/// ODBC environment attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OdbcVersion {
    /// Not yet set — calls requiring a version will fail with HY010.
    Unset = 0,
    Odbc3 = 3,
    Odbc3_80 = 380,
}

impl OdbcVersion {
    /// Whether the application declared ODBC 3.8, which gates the SQL Server
    /// extended C types (`SQL_C_SS_TIME2`, `SQL_C_SS_TIMESTAMPOFFSET`).
    ///
    /// Default binding resolution and `SQL_CA_SS_VARIANT_TYPE` metadata must
    /// answer this the same way, so both read it here rather than spelling the
    /// comparison out separately (`IS351ORLESSAPP`, `sqlcdesc.cpp:6474`).
    pub(crate) fn uses_3_80_types(self) -> bool {
        self == OdbcVersion::Odbc3_80
    }
}

impl TryFrom<u32> for OdbcVersion {
    type Error = ();

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            SQL_OV_ODBC3 => Ok(OdbcVersion::Odbc3),
            SQL_OV_ODBC3_80 => Ok(OdbcVersion::Odbc3_80),
            _ => Err(()),
        }
    }
}

/// Reports whether the Windows loader has begun tearing the process down.
///
/// `LdrShutdownProcess` sets this before it runs any `DLL_PROCESS_DETACH`
/// routine, and by then every thread but the one calling `ExitProcess` has
/// already been terminated — at an arbitrary instruction, possibly holding a
/// lock. Synchronizing with those threads is what the loader documentation
/// forbids during detach.
///
/// **Any teardown path that would touch the shared runtime must consult this
/// first.** `SharedRuntime::drop` is not the only one: an ODBC handle freed
/// from a host's `onexit` table cascades into cursor drains, `sp_unprepare`
/// round-trips, and data-at-execution unwinds, each of which reaches
/// `Runtime::block_on`. That is strictly worse than the `shutdown_background`
/// this type avoids — `block_on` parks the calling thread and needs the
/// scheduler's worker to drive the socket, so with that worker already
/// terminated the round-trip can never complete. Every such site is
/// best-effort cleanup the server redoes when the connection drops, so the
/// correct move during shutdown is to skip it (AB#47510).
///
/// Declared by hand rather than taken from the `windows` crate this crate
/// already depends on: the flag is an `ntdll` export that the Win32 metadata
/// does not cover, so neither `windows` 0.58 nor `windows-sys` 0.59 exposes it.
#[cfg(windows)]
pub(crate) fn process_is_shutting_down() -> bool {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlDllShutdownInProgress() -> u8;
    }
    // SAFETY: `RtlDllShutdownInProgress` is an undocumented but stable `ntdll`
    // export whose signature — `BOOLEAN RtlDllShutdownInProgress(VOID)` — is
    // asserted by the declaration above rather than checked by an import
    // library. It takes no arguments, writes through no out-parameter, and
    // returns a one-byte `BOOLEAN`, so the only way this could be unsound is
    // if that signature were wrong: a mismatched return width would read
    // uninitialised bytes of the return register and make the flag arbitrary,
    // which would leak every runtime rather than corrupt memory. The name is
    // also resolved at load time, so a missing export fails the driver's own
    // load rather than dispatching to the wrong address.
    unsafe { RtlDllShutdownInProgress() != 0 }
}

/// Non-Windows platforms do not terminate the process's other threads before
/// running library teardown, so the runtime can always be used normally.
#[cfg(not(windows))]
pub(crate) fn process_is_shutting_down() -> bool {
    false
}

/// How `SharedRuntime` lets go of its runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleasePolicy {
    /// Drop the runtime normally, waiting for its worker and blocking-pool
    /// threads to exit before returning. Required whenever the process is
    /// alive: `SQLFreeHandle(SQL_HANDLE_ENV)` returning is the host's signal
    /// that it may unload `mssqlodbc.dll`, and a runtime thread still running
    /// Tokio, mio, or driver code from this module when it does is a
    /// use-after-unload (AB#47831).
    Join,
    /// Signal nothing at all and leak the runtime. The only safe option once
    /// the loader has terminated the threads a join would wait on; the OS
    /// reclaims them moments later.
    Leak,
}

/// Chooses how to let go of the runtime. Takes the loader flag as an argument
/// rather than reading it, so both arms are reachable from a test — a live
/// test process can never observe the shutting-down one.
fn release_policy(process_is_shutting_down: bool) -> ReleasePolicy {
    if process_is_shutting_down {
        ReleasePolicy::Leak
    } else {
        ReleasePolicy::Join
    }
}

fn release(runtime: Runtime, policy: ReleasePolicy) {
    match policy {
        // Joining blocks until the runtime's worker and blocking-pool threads
        // exit, so a hang in SQLFreeHandle(ENV) stops here. Tracing is safe on
        // this arm: the process is alive by construction.
        ReleasePolicy::Join => {
            debug!("SharedRuntime: joining runtime threads");
            report_block_on_calls();
            drop(runtime)
        }
        // Deliberately silent, and it must stay that way. This arm runs once
        // the loader has terminated every thread but this one, and emitting an
        // event enters the subscriber synchronously — taking the stderr handle
        // or a layer's lock that a thread killed mid-instruction may still
        // hold. That is the AB#47510 hang this policy exists to avoid, so the
        // "nothing may be signalled or waited on" rule above covers tracing as
        // much as it covers the scheduler.
        ReleasePolicy::Leak => std::mem::forget(runtime),
    }
}

/// A Tokio runtime whose teardown is chosen by whether the process is still
/// alive, because the two states have opposite requirements.
///
/// **Process alive — [`ReleasePolicy::Join`], the default `Runtime` drop.**
/// Returning from `SQLFreeHandle(SQL_HANDLE_ENV)` tells the host it may unload
/// `mssqlodbc.dll`. Any runtime thread still executing Tokio, mio, or driver
/// code statically linked into this module at that point is running code that
/// is about to be unmapped. [`#459`] released the runtime with
/// `shutdown_background()`, which signals the scheduler and returns without
/// waiting, and that produced an intermittent `STATUS_STACK_BUFFER_OVERRUN`
/// while mio's IOCP completion buffer was being destroyed — roughly one crash
/// per 45 runs of a single e2e binary (AB#47831). DLL/thread lifetime is the
/// leading hypothesis for that fault rather than an established mechanism; the
/// captured stack proves only where it lands, not why. Either way, waiting for
/// the threads is what makes the unload safe, so the join is not optional.
///
/// **Process shutting down — [`ReleasePolicy::Leak`].** `SQLFreeHandle` can
/// also run long after Windows has force-terminated every thread but the one
/// calling `ExitProcess`: a host that defers the free to a C++ static
/// destructor or a CRT `onexit` handler reaches it from `DLL_PROCESS_DETACH`
/// inside `LdrShutdownProcess`. Joining there panics with "threads should not
/// terminate unexpectedly" (AB#47509), and `shutdown_background()` is no better
/// — it still takes the scheduler's locks, which a worker terminated
/// mid-instruction may have been holding, hanging the process instead
/// (AB#47510). Nothing may be signalled or waited on, so the runtime is leaked
/// and the OS reclaims its threads moments later. The unload hazard above does
/// not apply: the process is not going to run any more of this module's code.
///
/// This lives on the shared value rather than on `EnvHandle` so the guarantee
/// holds for whichever owner happens to release the last reference. A DBC that
/// outlives its ENV — which a non-conformant caller can produce, since
/// `SQLFreeHandle(ENV)` only `debug_assert!`s that the connection list is empty
/// — would otherwise pick the policy for neither state.
///
/// [`#459`]: https://github.com/microsoft/mssql-rs/pull/459
#[derive(Debug)]
pub(crate) struct SharedRuntime(ManuallyDrop<Runtime>);

impl SharedRuntime {
    fn new(runtime: Runtime) -> Self {
        Self(ManuallyDrop::new(runtime))
    }

    /// EXPERIMENT (A0′): drives `future` to completion on the calling thread.
    ///
    /// Shadows `Runtime::block_on` for every `dbc.runtime.block_on(..)` call.
    /// Unless `MSSQLODBC_TOKIO_BLOCK_ON` is set, it enters only the runtime's
    /// handle context, so Tokio timers, `spawn_blocking` and asynchronous
    /// sockets still work (the runtime's worker drives their drivers), and
    /// polls on a minimal park loop. That skips `enter_runtime` (a seed
    /// generator mutex, an RNG swap and the blocking-region guard), Tokio's
    /// parker and the per-poll coop budget.
    pub(crate) fn block_on<F: Future>(&self, future: F) -> F::Output {
        BLOCK_ON_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::trace!(future = std::any::type_name::<F>(), "block_on");
        let direct = !tokio_block_on_requested();
        // Box a large future before it moves again, as Tokio does, so this shim
        // adds no second large copy to the caller's stack: the nested recovery
        // path in `transaction_test` overflowed the stack in debug builds when
        // the future was moved through here by value.
        if size_of::<F>() > direct::BOX_FUTURE_THRESHOLD {
            self.block_on_with(direct, Box::pin(future))
        } else {
            self.block_on_with(direct, future)
        }
    }

    fn block_on_with<F: Future>(&self, direct: bool, future: F) -> F::Output {
        if !direct || !direct::available() {
            return self.0.block_on(future);
        }
        let _context = self.0.enter();
        direct::block_on(std::pin::pin!(future))
    }
}

/// EXPERIMENT (A0′): `MSSQLODBC_TOKIO_BLOCK_ON` restores `Runtime::block_on`,
/// to compare the two executors in one build.
fn tokio_block_on_requested() -> bool {
    static REQUESTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *REQUESTED.get_or_init(|| std::env::var_os("MSSQLODBC_TOKIO_BLOCK_ON").is_some())
}

/// EXPERIMENT (sync spike): whether the single-packet execute paths run
/// without polling a future; `MSSQLODBC_NO_SYNC_SPIKE` turns them off.
pub(crate) fn sync_spike_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("MSSQLODBC_NO_SYNC_SPIKE").is_none())
}

/// EXPERIMENT (sync spike): every `SharedRuntime::block_on` in the process,
/// printed when a runtime is released if `MSSQLODBC_REPORT_BLOCK_ON` is set,
/// to count the futures a timed workload still polls.
static BLOCK_ON_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn report_block_on_calls() {
    if std::env::var_os("MSSQLODBC_REPORT_BLOCK_ON").is_some() {
        eprintln!(
            "[mssql-odbc] block_on calls: {}",
            BLOCK_ON_CALLS.load(std::sync::atomic::Ordering::Relaxed)
        );
    }
}

/// A per-thread park loop: the waker sets `woken` before unparking, and the
/// loop parks only while `woken` is clear, so a wake that lands during a poll,
/// or an unpark token some other code consumed, is never lost.
mod direct {
    use std::cell::Cell;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread::Thread;

    /// Tokio's `BOX_FUTURE_THRESHOLD` (`runtime/mod.rs`).
    pub(super) const BOX_FUTURE_THRESHOLD: usize =
        if cfg!(debug_assertions) { 2048 } else { 16384 };

    struct Unparker {
        woken: AtomicBool,
        thread: Thread,
    }

    impl Wake for Unparker {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.woken.store(true, Ordering::Release);
            self.thread.unpark();
        }
    }

    struct Parker {
        unparker: Arc<Unparker>,
        waker: Waker,
        active: Cell<bool>,
    }

    thread_local! {
        static PARKER: Parker = {
            let unparker = Arc::new(Unparker {
                woken: AtomicBool::new(false),
                thread: std::thread::current(),
            });
            Parker {
                waker: Waker::from(Arc::clone(&unparker)),
                unparker,
                active: Cell::new(false),
            }
        };
    }

    /// Whether this thread's parker is usable; it is not once thread-local
    /// destructors have started.
    pub(super) fn available() -> bool {
        PARKER.try_with(|_| ()).is_ok()
    }

    struct Active<'a>(&'a Cell<bool>);

    impl Drop for Active<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }

    pub(super) fn block_on<G: Future + Unpin>(mut future: G) -> G::Output {
        PARKER.with(|parker| {
            // Mirrors Tokio's refusal to block a thread that is already
            // driving a `block_on`: the inner call would share this flag and
            // could consume the outer future's wake.
            assert!(
                !parker.active.replace(true),
                "Cannot block_on from within a block_on on the same thread"
            );
            let _active = Active(&parker.active);
            let mut context = Context::from_waker(&parker.waker);
            loop {
                if let Poll::Ready(output) = Pin::new(&mut future).poll(&mut context) {
                    return output;
                }
                while !parker.unparker.woken.swap(false, Ordering::Acquire) {
                    std::thread::park();
                }
            }
        })
    }
}

impl std::ops::Deref for SharedRuntime {
    type Target = Runtime;

    fn deref(&self) -> &Runtime {
        &self.0
    }
}

impl Drop for SharedRuntime {
    fn drop(&mut self) {
        // SAFETY: `drop` runs at most once and nothing reads `self.0` after
        // this, so taking ownership out of the `ManuallyDrop` is sound. Taking
        // it by value is what lets `release` choose between dropping the
        // `Runtime` and forgetting it; the default drop glue would always join.
        let runtime = unsafe { ManuallyDrop::take(&mut self.0) };
        release(runtime, release_policy(process_is_shutting_down()));
    }
}

/// Environment handle
///
/// One ENV is typically allocated per application. It owns connection handles
/// and stores environment-level attributes (ODBC version, connection pooling mode).
///
/// Thread-safety: The `inner` mutex protects mutable state. msodbcsql serializes
/// via an environment-level critical section (Unix) or relies on the Driver
/// Manager (Windows). We always protect with a mutex for safety regardless of platform.
/// `object_type` is set once at construction and never mutated; `inner` protects all mutable state.
#[derive(Debug)]
pub(crate) struct EnvHandle {
    pub(crate) object_type: HandleType,
    pub(crate) inner: Mutex<EnvState>,
    /// Shared Tokio runtime for all connections on this ENV, in an `Arc` so
    /// DBCs can hold a reference without lifetime issues. Shutdown is handled
    /// by `SharedRuntime`'s own `Drop`, so this handle needs no `Drop` of its
    /// own and the field is never vacated while the ENV is live.
    pub(crate) runtime: Arc<SharedRuntime>,
}

/// Mutable state within an environment handle, protected by `inner`.
#[derive(Debug)]
pub(crate) struct EnvState {
    pub(crate) diag_records: DiagRecords,
    pub(crate) odbc_version: OdbcVersion,
    #[allow(dead_code)]
    pub(crate) output_nts: bool,
    /// Active child DBC handles
    pub(crate) connections: Vec<*mut c_void>,
}

impl HasDiagnostics for EnvState {
    fn diag_records(&self) -> &[DiagRecord] {
        &self.diag_records
    }
    fn diag_records_mut(&mut self) -> &mut DiagRecords {
        &mut self.diag_records
    }
}

/// Builds the runtime an ENV owns. Extracted from `EnvHandle::new` so the
/// release-policy tests can construct one without an ENV around it.
fn new_runtime() -> io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .inspect_err(|e| {
            error!(%e, "failed to create Tokio runtime");
        })
}

impl EnvHandle {
    pub(crate) fn new() -> io::Result<Self> {
        let runtime = new_runtime()?;
        Ok(Self {
            object_type: HandleType::Env,
            inner: Mutex::new(EnvState {
                diag_records: Default::default(),
                odbc_version: OdbcVersion::Unset,
                output_nts: true, // SQL_ATTR_OUTPUT_NTS defaults to SQL_TRUE
                connections: Vec::new(),
            }),
            runtime: Arc::new(SharedRuntime::new(runtime)),
        })
    }
}

impl HasObjectType for EnvHandle {
    fn object_type_mut(&mut self) -> &mut HandleType {
        &mut self.object_type
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    const SETTLE: Duration = Duration::from_secs(5);
    /// Long enough that a release which does not wait will observably return
    /// while the task is still running, short enough not to stall the suite.
    const WORK: Duration = Duration::from_millis(300);

    /// Parks a blocking task that flips `finished` on its way out, and returns
    /// once the task is confirmed running so a later release has genuine
    /// in-flight blocking work to wait for.
    fn park_blocking_task(runtime: &Runtime, finished: Arc<AtomicBool>) {
        let (started_tx, started_rx) = mpsc::channel();
        runtime.spawn_blocking(move || {
            let _ = started_tx.send(());
            thread::sleep(WORK);
            finished.store(true, Ordering::SeqCst);
        });
        started_rx
            .recv_timeout(SETTLE)
            .expect("blocking task should have started");
    }

    /// Guards the gate that `SQL_CA_SS_VARIANT_TYPE` metadata and default
    /// binding resolution both read: if the two ever disagree, a variant
    /// column reports a C type the driver will not then accept in a bind.
    #[test]
    fn only_odbc_3_80_uses_the_extended_c_types() {
        assert!(!OdbcVersion::Unset.uses_3_80_types());
        assert!(!OdbcVersion::Odbc3.uses_3_80_types());
        assert!(OdbcVersion::Odbc3_80.uses_3_80_types());
    }

    #[test]
    fn only_supported_odbc_3_versions_are_representable() {
        assert_eq!(OdbcVersion::try_from(SQL_OV_ODBC3), Ok(OdbcVersion::Odbc3));
        assert_eq!(
            OdbcVersion::try_from(SQL_OV_ODBC3_80),
            Ok(OdbcVersion::Odbc3_80)
        );
        assert_eq!(OdbcVersion::try_from(2), Err(()));
        assert_eq!(OdbcVersion::try_from(0), Err(()));
        assert_eq!(OdbcVersion::try_from(u32::MAX), Err(()));
    }

    /// The regression guard for AB#47831. Returning from `SQLFreeHandle(ENV)`
    /// is the host's cue that it may unload the DLL, so a live-process release
    /// must not return while a runtime thread is still executing code from this
    /// module. `shutdown_background` — the [#459] behaviour this replaces —
    /// signals and returns immediately, so it fails this test: the flag is
    /// still false when the release returns.
    ///
    /// [#459]: https://github.com/microsoft/mssql-rs/pull/459
    #[test]
    fn the_join_policy_waits_for_blocking_work_to_finish() {
        let runtime = new_runtime().expect("failed to build runtime for test");
        let finished = Arc::new(AtomicBool::new(false));
        park_blocking_task(&runtime, Arc::clone(&finished));

        release(runtime, ReleasePolicy::Join);

        assert!(
            finished.load(Ordering::SeqCst),
            "Join returned while a blocking task was still running; the host may \
             unload this DLL as soon as SQLFreeHandle(ENV) returns (AB#47831)"
        );
    }

    /// The same guarantee through the real teardown path, so the policy cannot
    /// be right while `Drop` fails to reach it.
    #[test]
    fn dropping_env_handle_waits_for_blocking_work_to_finish() {
        let env = EnvHandle::new().expect("failed to create EnvHandle for test");
        let finished = Arc::new(AtomicBool::new(false));
        park_blocking_task(&env.runtime, Arc::clone(&finished));

        drop(env);

        assert!(
            finished.load(Ordering::SeqCst),
            "dropping EnvHandle returned while a blocking task was still running"
        );
    }

    /// The ENV is not always the last owner: `SQLFreeHandle(ENV)` only
    /// `debug_assert!`s that the connection list is empty, so a non-conformant
    /// caller can free the ENV while a DBC still holds a runtime reference. The
    /// wait has to happen whenever the *last* reference goes, not whenever the
    /// ENV does.
    #[test]
    fn dropping_a_dbc_that_outlived_its_env_waits_for_blocking_work_to_finish() {
        let env = EnvHandle::new().expect("failed to create EnvHandle for test");
        let dbc_runtime = Arc::clone(&env.runtime);
        let finished = Arc::new(AtomicBool::new(false));
        park_blocking_task(&env.runtime, Arc::clone(&finished));

        drop(env);
        assert!(
            !finished.load(Ordering::SeqCst),
            "dropping the ENV must not have released the runtime; the DBC still holds a reference"
        );

        drop(dbc_runtime);

        assert!(
            finished.load(Ordering::SeqCst),
            "dropping the last DBC runtime reference returned while a blocking task was running"
        );
    }

    /// The mapping `Drop` relies on. Guards the condition itself: dropping it
    /// and always returning `Join` restores the AB#47510 hang, and this is the
    /// only test that can see that, since a live test process never observes
    /// the loader flag as true.
    #[test]
    fn only_a_shutting_down_process_selects_the_leak_policy() {
        assert_eq!(release_policy(true), ReleasePolicy::Leak);
        assert_eq!(release_policy(false), ReleasePolicy::Join);
    }

    /// The flag feeding the mapping above reads false while the process is
    /// alive, so a normal `SQLFreeHandle(ENV)` really does take `Join`.
    #[test]
    fn a_live_process_is_not_reported_as_shutting_down() {
        assert!(!process_is_shutting_down());
    }

    /// Runs a task on `handle` and reports whether its scheduler is still
    /// executing work. A released runtime stops polling, so the task never
    /// runs and the receiver times out; a leaked one keeps its worker alive.
    fn scheduler_still_runs_tasks(handle: &tokio::runtime::Handle) -> bool {
        let (ran_tx, ran_rx) = mpsc::channel();
        handle.spawn(async move {
            let _ = ran_tx.send(());
        });
        ran_rx.recv_timeout(SETTLE / 2).is_ok()
    }

    /// The regression guard for AB#47510. `Leak` exists so that nothing is
    /// signalled or waited on once the loader has terminated the scheduler's
    /// threads, and the only in-process evidence of "touched nothing" is that
    /// the scheduler is still running afterwards. Swapping this to either
    /// `Join` or `shutdown_background` flips it.
    #[test]
    fn the_leak_policy_touches_nothing_and_leaves_the_runtime_running() {
        let runtime = new_runtime().expect("failed to build runtime for test");
        let handle = runtime.handle().clone();

        release(runtime, ReleasePolicy::Leak);

        assert!(
            scheduler_still_runs_tasks(&handle),
            "Leak must not touch the scheduler; a released runtime stops polling, \
             which is exactly the teardown AB#47510 hangs on"
        );
    }

    /// Records whether any event reached the subscriber.
    struct EventSpy(Arc<AtomicBool>);

    impl tracing::Subscriber for EventSpy {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
            Some(tracing::level_filters::LevelFilter::TRACE)
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, _: &tracing::Event<'_>) {
            self.0.store(true, Ordering::SeqCst);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The companion guard to the one above, for the other thing `Leak`
    /// must not touch. `scheduler_still_runs_tasks` only proves the runtime
    /// was left alone; emitting a trace event is just as forbidden here,
    /// because dispatching one enters the subscriber synchronously and can
    /// block on a lock held by a thread the loader already terminated —
    /// AB#47510 again, by a different route.
    #[test]
    fn the_leak_policy_does_not_enter_the_trace_subscriber() {
        let entered = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&entered);
        let runtime = new_runtime().expect("failed to build runtime for test");

        tracing::subscriber::with_default(EventSpy(observed), || {
            release(runtime, ReleasePolicy::Leak);

            assert!(
                !entered.load(Ordering::SeqCst),
                "the shutdown leak policy must not emit a trace event: dispatching \
                 one takes locks that a force-terminated thread may still hold"
            );

            // Positive control. Without it the assertion above would also hold
            // for a spy that never fires at all, making this test vacuous.
            debug!("control event");
            assert!(
                entered.load(Ordering::SeqCst),
                "the spy observed no event even when one was emitted, so the \
                 assertion above proves nothing"
            );
        });
    }

    mod direct_block_on {
        use super::*;

        fn shared() -> SharedRuntime {
            SharedRuntime::new(new_runtime().expect("failed to build runtime for test"))
        }

        /// Entering a second runtime from inside the future is what Tokio's
        /// `enter_runtime` forbids, so it succeeds only when that is skipped.
        fn enters_another_runtime(runtime: &SharedRuntime, direct: bool) -> bool {
            let other = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on_with(direct, async { other.block_on(async {}) })
            }))
            .is_ok()
        }

        #[test]
        fn the_direct_executor_skips_entering_the_runtime() {
            let runtime = shared();
            assert!(enters_another_runtime(&runtime, true));
            assert!(
                !enters_another_runtime(&runtime, false),
                "Tokio's block_on enters the runtime, so the oracle must fail for it"
            );
        }

        /// A sleep and a socket read complete only through the drivers the
        /// runtime's worker runs, waking this thread across threads.
        #[test]
        fn tokio_timers_and_sockets_wake_the_parked_thread() {
            use tokio::io::AsyncReadExt;
            let runtime = shared();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let byte = runtime.block_on_with(true, async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
                let writer = thread::spawn(move || {
                    let (mut peer, _) = listener.accept().unwrap();
                    thread::sleep(Duration::from_millis(20));
                    std::io::Write::write_all(&mut peer, b"x").unwrap();
                });
                let mut byte = [0u8; 1];
                stream.read_exact(&mut byte).await.unwrap();
                writer.join().unwrap();
                byte
            });
            assert_eq!(&byte, b"x");
        }

        #[test]
        fn spawn_blocking_work_is_awaited() {
            let runtime = shared();
            let value = runtime.block_on_with(true, async {
                tokio::task::spawn_blocking(|| 7).await.unwrap()
            });
            assert_eq!(value, 7);
        }

        /// A future above Tokio's boxing threshold is boxed before it moves on.
        #[test]
        fn a_large_future_is_driven_to_completion() {
            let runtime = shared();
            let large = [1u8; direct::BOX_FUTURE_THRESHOLD + 1];
            let sum = runtime.block_on(async move {
                tokio::task::yield_now().await;
                large.iter().map(|&b| u32::from(b)).sum::<u32>()
            });
            assert_eq!(sum as usize, direct::BOX_FUTURE_THRESHOLD + 1);
        }

        /// A panic inside a poll must not leave the thread marked as driving
        /// a `block_on`, or every later call on it would panic.
        #[test]
        fn a_panicking_future_leaves_the_thread_usable() {
            let runtime = shared();
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on_with(true, async { panic!("boom") })
            }));
            assert!(panicked.is_err());
            assert_eq!(runtime.block_on_with(true, async { 3 }), 3);
        }

        #[test]
        fn a_nested_block_on_panics_instead_of_losing_a_wake() {
            let runtime = shared();
            let nested = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on_with(true, async { runtime.block_on_with(true, async {}) })
            }));
            assert!(nested.is_err());
        }
    }
}
