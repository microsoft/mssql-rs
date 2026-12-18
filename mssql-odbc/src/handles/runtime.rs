// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, Weak};
use std::thread;

use tokio::runtime::Runtime;
use tracing::{debug, error};

/// Reports whether the Windows loader has begun tearing the process down.
///
/// `LdrShutdownProcess` sets this before it runs any `DLL_PROCESS_DETACH`
/// routine, and by then every thread but the one calling `ExitProcess` has
/// already been terminated — at an arbitrary instruction, possibly holding a
/// lock. Synchronizing with those threads is what the loader documentation
/// forbids during detach.
///
/// **Any teardown path that would touch a connection runtime must consult this
/// first.** `ConnectionRuntime::drop` is not the only one: an ODBC handle freed
/// from a host's `onexit` table cascades into cursor drains, `sp_unprepare`
/// round-trips, and data-at-execution unwinds, each of which reaches
/// `Runtime::block_on`. That is strictly worse than the `shutdown_background`
/// this type avoids: a thread the loader terminated inside `block_on` may
/// still own the `current_thread` runtime's core, so a new `block_on` waits
/// for it forever. Every such site is best-effort cleanup the server redoes
/// when the connection drops, so the correct move during shutdown is to skip
/// it (AB#47510).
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

/// How `ConnectionRuntime` lets go of its runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleasePolicy {
    /// Drop the runtime normally, waiting for its blocking-pool threads to
    /// exit before returning. Required whenever the process is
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
        // Joining blocks until the runtime's blocking-pool threads exit. Only
        // a free with no reaper to take the runtime reaches this, so a hang
        // here is in `SQLFreeHandle(DBC)`. Tracing is safe on this arm: the
        // process is alive by construction.
        ReleasePolicy::Join => {
            debug!("ConnectionRuntime: joining runtime threads");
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

/// A connection's Tokio runtime, whose teardown is chosen by whether the
/// process is still alive, because the two states have opposite requirements.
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
/// **Where the join happens.** On its ENV's [`RuntimeReaper`] while the ENV is
/// alive; inline otherwise (a non-conformant caller freed the ENV first, which
/// `SQLFreeHandle(ENV)` only `debug_assert!`s against).
///
/// [`#459`]: https://github.com/microsoft/mssql-rs/pull/459
#[derive(Debug)]
pub(crate) struct ConnectionRuntime {
    runtime: ManuallyDrop<Runtime>,
    reaper: Weak<RuntimeReaper>,
}

impl ConnectionRuntime {
    fn new(runtime: Runtime, reaper: Weak<RuntimeReaper>) -> Self {
        Self {
            runtime: ManuallyDrop::new(runtime),
            reaper,
        }
    }
}

impl ConnectionRuntime {
    /// EXPERIMENT (sync spike): `Runtime::block_on`, counted. As an inherent
    /// method it shadows the `Deref` one, so every `dbc.runtime.block_on` call
    /// is counted.
    pub(crate) fn block_on<F: Future>(&self, future: F) -> F::Output {
        BLOCK_ON_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::trace!(future = std::any::type_name::<F>(), "block_on");
        self.runtime.block_on(future)
    }
}

/// EXPERIMENT (sync spike): whether the single-packet execute paths run
/// without polling a future; `MSSQLODBC_NO_SYNC_SPIKE` turns them off.
pub(crate) fn sync_spike_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("MSSQLODBC_NO_SYNC_SPIKE").is_none())
}

/// EXPERIMENT (sync spike): every `ConnectionRuntime::block_on` in the
/// process, printed when a connection's runtime is freed if
/// `MSSQLODBC_REPORT_BLOCK_ON` is set, to count the futures a timed workload
/// still polls.
static BLOCK_ON_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn report_block_on_calls() {
    if std::env::var_os("MSSQLODBC_REPORT_BLOCK_ON").is_some() {
        eprintln!(
            "[mssql-odbc] block_on calls: {}",
            BLOCK_ON_CALLS.load(std::sync::atomic::Ordering::Relaxed)
        );
    }
}

impl std::ops::Deref for ConnectionRuntime {
    type Target = Runtime;

    fn deref(&self) -> &Runtime {
        &self.runtime
    }
}

impl Drop for ConnectionRuntime {
    fn drop(&mut self) {
        // SAFETY: `drop` runs at most once and nothing reads `self.runtime`
        // after this, so taking ownership out of the `ManuallyDrop` is sound.
        // Taking it by value is what lets `release` choose between dropping the
        // `Runtime` and forgetting it; the default drop glue would always join.
        let runtime = unsafe { ManuallyDrop::take(&mut self.runtime) };
        let shutting_down = process_is_shutting_down();
        // Not while shutting down: printing takes locks a terminated thread may hold.
        if !shutting_down {
            report_block_on_calls();
        }
        release_connection_runtime(
            runtime,
            &self.reaper,
            release_policy(shutting_down),
            RuntimeReaper::retire,
        );
    }
}

/// Hands a freed connection's runtime to its ENV's reaper, or releases it
/// inline when there is none or the reaper cannot take it. `policy` and
/// `retire` are arguments so tests can reach the `Leak` arm and a failed
/// retirement.
fn release_connection_runtime(
    runtime: Runtime,
    reaper: &Weak<RuntimeReaper>,
    policy: ReleasePolicy,
    retire: impl FnOnce(&RuntimeReaper, Runtime) -> Result<(), Runtime>,
) {
    // Checked first: upgrading touches the reaper's reference count and
    // retiring takes its lock, neither of which `Leak` may do.
    if policy == ReleasePolicy::Join
        && let Some(reaper) = reaper.upgrade()
    {
        match retire(&reaper, runtime) {
            Ok(()) => return,
            Err(runtime) => return release(runtime, policy),
        }
    }
    release(runtime, policy);
}

/// Builds the runtime a DBC owns. `current_thread` lets the thread inside
/// `block_on` drive the reactor itself, so a round trip that has to wait
/// costs one wakeup instead of a worker hop (ADO 50014).
pub(crate) fn new_connection_runtime(reaper: Weak<RuntimeReaper>) -> io::Result<ConnectionRuntime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .inspect_err(|e| {
            error!(%e, "failed to create connection Tokio runtime");
        })
        .map(|runtime| ConnectionRuntime::new(runtime, reaper))
}

type ReaperWork = Box<dyn FnOnce() + Send>;

/// Drops each retired connection runtime on a thread of its own, and joins
/// those threads when the ENV is freed.
///
/// Dropping a runtime waits for its `spawn_blocking` work, which a login
/// timeout can abandon mid-call (`getaddrinfo`, Kerberos, hyper's resolver
/// under Entra token acquisition) and mssql-tds cannot redirect, so
/// `SQLFreeHandle(DBC)` must not do it inline. One thread per runtime rather
/// than one serial thread, so a stuck runtime does not hold back the ones
/// retired after it, and their reactors' file descriptors. Finished threads
/// are joined on the next retirement. Dropping the reaper joins the rest,
/// which is what lets `SQLFreeHandle(ENV)` keep the [`ReleasePolicy::Join`]
/// guarantee for every connection it owned.
#[derive(Debug, Default)]
pub(crate) struct RuntimeReaper {
    threads: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl RuntimeReaper {
    /// Gives the runtime back when it cannot be retired, for the caller to join.
    fn retire(&self, runtime: Runtime) -> Result<(), Runtime> {
        self.retire_with(runtime, |work| {
            thread::Builder::new()
                .name("mssql-odbc-runtime-reaper".to_owned())
                .spawn(work)
        })
    }

    fn retire_with(
        &self,
        runtime: Runtime,
        spawn: impl FnOnce(ReaperWork) -> io::Result<thread::JoinHandle<()>>,
    ) -> Result<(), Runtime> {
        // The runtime goes back to the caller if the spawn fails, so it is
        // held in a slot the thread takes from rather than moved into it.
        let slot = Arc::new(Mutex::new(Some(runtime)));
        let taken = Arc::clone(&slot);
        let thread = match spawn(Box::new(move || {
            drop(taken.lock().ok().and_then(|mut slot| slot.take()));
        })) {
            Ok(thread) => thread,
            Err(e) => {
                error!(%e, "RuntimeReaper: failed to start; joining the runtime inline");
                return slot
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .map_or(Ok(()), Err);
            }
        };
        // Spawned and joined outside the lock, so concurrent frees on one ENV
        // only serialize on the list update.
        let to_join = match self.threads.lock() {
            Ok(mut threads) => {
                let (done, running) = std::mem::take(&mut *threads)
                    .into_iter()
                    .partition(|thread| thread.is_finished());
                *threads = running;
                threads.push(thread);
                done
            }
            Err(_) => {
                // Unrecorded, the ENV could not join it before an unload.
                error!("RuntimeReaper: mutex poisoned; joining the runtime inline");
                vec![thread]
            }
        };
        // Joined, not just dropped: a finished thread may still be running
        // thread-local destructors from this module.
        for thread in to_join {
            let _ = thread.join();
        }
        Ok(())
    }
}

impl Drop for RuntimeReaper {
    fn drop(&mut self) {
        // Recovered from poison, unlike handle state: there is no `SQL_ERROR`
        // to return from a drop, the list holds no invariant a panic could
        // break, and forgetting it would trade a poisoned lock for a
        // use-after-unload (AB#47831). `get_mut` because the `Leak` arm must
        // not take a lock.
        let threads = std::mem::take(
            self.threads
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        release_threads(threads, release_policy(process_is_shutting_down()));
    }
}

/// Joins retired runtimes' threads, or leaks them once the loader may already
/// have terminated them. `policy` is an argument so a test can reach `Leak`.
fn release_threads(threads: Vec<thread::JoinHandle<()>>, policy: ReleasePolicy) {
    match policy {
        ReleasePolicy::Join => {
            if !threads.is_empty() {
                debug!(
                    count = threads.len(),
                    "RuntimeReaper: joining retired connection runtimes"
                );
            }
            for thread in threads {
                let _ = thread.join();
            }
        }
        ReleasePolicy::Leak => std::mem::forget(threads),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    const SETTLE: Duration = Duration::from_secs(5);
    /// Bounds how long a parked task waits for its release, so a teardown that
    /// wrongly waits for it fails an assertion instead of hanging the suite.
    const HOLD: Duration = Duration::from_secs(10);
    /// How long a released task keeps running, so a release that does not wait
    /// for it observably returns first.
    const WORK: Duration = Duration::from_millis(300);

    /// A runtime with a worker, so a leaked one visibly keeps running tasks.
    fn multi_thread_runtime() -> Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("failed to build runtime for test")
    }

    fn connection_runtime(reaper: &Arc<RuntimeReaper>) -> ConnectionRuntime {
        new_connection_runtime(Arc::downgrade(reaper))
            .expect("failed to create connection runtime for test")
    }

    /// Blocking work held until [`Self::release`], which then runs for
    /// [`WORK`] and flips `finished`.
    pub(crate) struct ParkedTask {
        release: mpsc::Sender<()>,
        finished: Arc<AtomicBool>,
    }

    impl ParkedTask {
        pub(crate) fn release(&self) {
            let _ = self.release.send(());
        }

        pub(crate) fn finished(&self) -> bool {
            self.finished.load(Ordering::SeqCst)
        }
    }

    /// Parks a blocking task and returns once it is confirmed running, so a
    /// later release has genuine in-flight blocking work to wait for.
    pub(crate) fn park_blocking_task(runtime: &Runtime) -> ParkedTask {
        let (started_tx, started_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        runtime.spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(HOLD);
            thread::sleep(WORK);
            flag.store(true, Ordering::SeqCst);
        });
        started_rx
            .recv_timeout(SETTLE)
            .expect("blocking task should have started");
        ParkedTask { release, finished }
    }

    fn poison(reaper: &RuntimeReaper) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = reaper.threads.lock().unwrap();
            panic!("poison the reaper lock");
        }));
        assert!(reaper.threads.is_poisoned());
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
        let runtime = multi_thread_runtime();
        let task = park_blocking_task(&runtime);
        task.release();

        release(runtime, ReleasePolicy::Join);

        assert!(
            task.finished(),
            "Join returned while a blocking task was still running; the host may \
             unload this DLL as soon as SQLFreeHandle(ENV) returns (AB#47831)"
        );
    }

    /// One retired runtime stuck on blocking work (a `getaddrinfo` the login
    /// timeout abandoned) must not hold back the runtimes retired after it, or
    /// a long-lived ENV that keeps opening and freeing connections accumulates
    /// their reactors until it runs out of descriptors.
    #[test]
    fn a_stuck_retired_runtime_does_not_hold_back_later_ones() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let reaper = Arc::new(RuntimeReaper::default());
        let stuck = connection_runtime(&reaper);
        let task = park_blocking_task(&stuck);
        drop(stuck);

        // A current_thread runtime drops its never-polled tasks when it is
        // dropped, so this flag flips exactly when the reaper reclaims it.
        let idle = connection_runtime(&reaper);
        let reclaimed = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(Arc::clone(&reclaimed));
        idle.spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        drop(idle);

        let deadline = std::time::Instant::now() + SETTLE;
        while !reclaimed.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let reclaimed_while_stuck = reclaimed.load(Ordering::SeqCst) && !task.finished();
        task.release();
        drop(reaper);
        assert!(
            reclaimed_while_stuck,
            "a runtime retired after a stuck one was not reclaimed until the stuck one finished"
        );
        assert!(
            task.finished(),
            "dropping the reaper did not join the stuck runtime"
        );
    }

    /// `SQLFreeHandle(ENV)` only `debug_assert!`s that the connection list is
    /// empty, so a non-conformant caller can free the ENV first. With no reaper
    /// left to hand the runtime to, the connection's own free has to wait.
    #[test]
    fn a_connection_that_outlived_its_reaper_joins_its_runtime_inline() {
        let reaper = Arc::new(RuntimeReaper::default());
        let runtime = connection_runtime(&reaper);
        let task = park_blocking_task(&runtime);

        drop(reaper);
        assert!(
            !task.finished(),
            "dropping the reaper released a runtime it did not own yet"
        );

        task.release();
        drop(runtime);
        assert!(
            task.finished(),
            "a connection freed after its reaper returned while its blocking work was running"
        );
    }

    /// A failed spawn must hand the runtime back intact, so the caller's
    /// inline join still waits for it rather than the runtime being lost.
    #[test]
    fn a_failed_reaper_spawn_returns_the_runtime_to_the_caller() {
        let reaper = RuntimeReaper::default();
        let runtime = multi_thread_runtime();

        let returned = reaper
            .retire_with(runtime, |_work| Err(io::Error::other("no threads left")))
            .expect_err("a failed spawn must return the runtime");

        assert_eq!(returned.block_on(async { 7 }), 7);
        assert!(reaper.threads.lock().unwrap().is_empty());
    }

    /// A thread the reaper cannot record is one the ENV cannot join before an
    /// unload, so a poisoned list must make the free wait for it instead.
    #[test]
    fn a_poisoned_reaper_joins_the_retired_runtime_before_returning() {
        let reaper = RuntimeReaper::default();
        poison(&reaper);
        let runtime = multi_thread_runtime();
        let task = park_blocking_task(&runtime);
        task.release();

        assert!(reaper.retire(runtime).is_ok());
        assert!(
            task.finished(),
            "an unrecorded reaper thread was left running past the free"
        );
    }

    /// The ENV's join is the unload guarantee, so a poisoned list must still
    /// be joined rather than forgotten.
    #[test]
    fn dropping_a_poisoned_reaper_still_joins_its_threads() {
        let reaper = Arc::new(RuntimeReaper::default());
        let runtime = connection_runtime(&reaper);
        let task = park_blocking_task(&runtime);
        drop(runtime);
        poison(&reaper);

        task.release();
        drop(reaper);
        assert!(
            task.finished(),
            "dropping a poisoned reaper returned while a retired runtime was running"
        );
    }

    /// Each retirement joins the threads that have finished, so a long-lived
    /// ENV that keeps freeing connections holds one handle per runtime still
    /// being dropped, not one per connection it ever freed.
    #[test]
    fn finished_reaper_threads_are_joined_at_the_next_retirement() {
        let reaper = Arc::new(RuntimeReaper::default());
        for _ in 0..3 {
            drop(connection_runtime(&reaper));
            let deadline = std::time::Instant::now() + SETTLE;
            while !reaper
                .threads
                .lock()
                .unwrap()
                .iter()
                .all(thread::JoinHandle::is_finished)
                && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(
            reaper.threads.lock().unwrap().len(),
            1,
            "finished reaper threads were kept instead of joined"
        );
    }

    /// When the reaper hands the runtime back, the free itself must wait for
    /// it, or nothing joins it before an unload (AB#47831).
    #[test]
    fn a_runtime_the_reaper_hands_back_is_joined_before_the_free_returns() {
        let reaper = Arc::new(RuntimeReaper::default());
        let runtime = multi_thread_runtime();
        let task = park_blocking_task(&runtime);
        task.release();

        release_connection_runtime(
            runtime,
            &Arc::downgrade(&reaper),
            ReleasePolicy::Join,
            |_, runtime| Err(runtime),
        );

        assert!(
            task.finished(),
            "a runtime the reaper handed back was not joined before the free returned"
        );
    }

    /// `Leak` must not reach the reaper, whose lock a terminated thread may
    /// hold, and must leave the runtime running (AB#47510).
    #[test]
    fn the_leak_policy_neither_retires_nor_releases_a_connection_runtime() {
        let reaper = Arc::new(RuntimeReaper::default());
        let runtime = multi_thread_runtime();
        let handle = runtime.handle().clone();
        let retired = AtomicBool::new(false);

        release_connection_runtime(
            runtime,
            &Arc::downgrade(&reaper),
            ReleasePolicy::Leak,
            |_, runtime| {
                retired.store(true, Ordering::SeqCst);
                Err(runtime)
            },
        );

        assert!(
            !retired.load(Ordering::SeqCst),
            "Leak handed the runtime to the reaper"
        );
        assert!(
            scheduler_still_runs_tasks(&handle),
            "Leak released the runtime"
        );
    }

    /// Dropping the reaper during loader shutdown must not wait for threads
    /// the loader may already have terminated (AB#47510).
    #[test]
    fn the_leak_policy_does_not_wait_for_retired_threads() {
        let (release, release_rx) = mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        let thread = thread::spawn(move || {
            let _ = release_rx.recv_timeout(HOLD);
            flag.store(true, Ordering::SeqCst);
        });

        release_threads(vec![thread], ReleasePolicy::Leak);

        let waited = finished.load(Ordering::SeqCst);
        let _ = release.send(());
        assert!(!waited, "Leak waited for a retired thread");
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
        let runtime = multi_thread_runtime();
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
        let runtime = multi_thread_runtime();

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
}
