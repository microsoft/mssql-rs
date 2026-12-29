// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use deadpool::managed::{Manager, Metrics, Object, Pool, RecycleResult};
use tokio::runtime::Id;
use tokio::time::{Instant, Sleep};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::config::PoolConfig;
use super::control::AcquireControl;
use super::error::{AcquireStage, PoolError, PoolResult};
use super::manager::{Activity, RETIRED_DRAIN_BOUND, Retired, check_runtime};

pub(super) fn lock<T>(mutex: &Mutex<T>) -> PoolResult<MutexGuard<'_, T>> {
    mutex.lock().map_err(|_| PoolError::Internal {
        reason: "poisoned state mutex",
    })
}

struct Cached<C> {
    value: C,
    returned: Instant,
}

struct Slot<C> {
    cached: Mutex<Option<Cached<C>>>,
}

struct SlotManager<C>(PhantomData<fn() -> C>);

impl<C: Send + 'static> Manager for SlotManager<C> {
    type Type = Slot<C>;
    type Error = Infallible;

    async fn create(&self) -> Result<Self::Type, Infallible> {
        Ok(Slot {
            cached: Mutex::new(None),
        })
    }

    async fn recycle(&self, _: &mut Self::Type, _: &Metrics) -> RecycleResult<Infallible> {
        Ok(())
    }
}

type OwnedSlot<C> = Object<SlotManager<C>>;
type Get<C> = Pin<
    Box<dyn Future<Output = Result<OwnedSlot<C>, deadpool::managed::PoolError<Infallible>>> + Send>,
>;

#[derive(Clone, Copy)]
enum Failure {
    Closed,
    Cancelled,
    Timeout,
    Internal,
}

impl Failure {
    fn error(self) -> PoolError {
        match self {
            Self::Closed => PoolError::Closed,
            Self::Cancelled => PoolError::Cancelled,
            Self::Timeout => PoolError::AcquireTimeout {
                stage: AcquireStage::Wait,
            },
            Self::Internal => PoolError::Internal {
                reason: "slot scheduler failed",
            },
        }
    }
}

struct Pending<C: Send + 'static> {
    get: Option<Get<C>>,
    assigned: Option<OwnedSlot<C>>,
    deadline: Instant,
    cancel: CancellationToken,
    waker: Waker,
    failure: Option<Failure>,
}

struct State<C: Send + 'static> {
    generation: u64,
    accepting: bool,
    cancel: CancellationToken,
    demand: usize,
    retiring: usize,
    pending: HashMap<u64, Pending<C>>,
    next_id: u64,
}

// Only semaphore/get bookkeeping uses this waker. Executor callbacks are flushed
// after releasing state locks, including when a queued get future is dropped.
#[derive(Default)]
struct WakeBatch(Mutex<Vec<Waker>>);

impl WakeBatch {
    fn push(&self, waker: Waker) {
        self.0
            .lock()
            .expect("wake batch contains no callbacks while locked")
            .push(waker);
    }

    fn flush(&self) {
        let wakers = std::mem::take(
            &mut *self
                .0
                .lock()
                .expect("wake batch contains no callbacks while locked"),
        );
        for waker in wakers {
            waker.wake();
        }
    }
}

struct DeferredWake {
    batch: Arc<WakeBatch>,
    target: Waker,
}

impl Wake for DeferredWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.batch.push(self.target.clone());
    }
}

pub(super) struct PerKeyPool<C: Send + 'static> {
    slots: Pool<SlotManager<C>>,
    state: Mutex<State<C>>,
    config: PoolConfig,
    runtime: Id,
    wakes: Arc<WakeBatch>,
    activity: Arc<Activity>,
    retired: Weak<Retired<C>>,
}

impl<C: Send + 'static> PerKeyPool<C> {
    pub(super) fn new(
        config: PoolConfig,
        generation: u64,
        activity: Arc<Activity>,
        runtime: Id,
        retired: Weak<Retired<C>>,
    ) -> PoolResult<Arc<Self>> {
        let slots = Pool::builder(SlotManager(PhantomData))
            .max_size(config.max_size().get())
            .build()
            .map_err(|_| PoolError::Internal {
                reason: "slot scheduler construction failed",
            })?;
        Ok(Arc::new(Self {
            slots,
            state: Mutex::new(State {
                generation,
                accepting: true,
                cancel: CancellationToken::new(),
                demand: 0,
                retiring: 0,
                pending: HashMap::new(),
                next_id: 0,
            }),
            config,
            runtime,
            wakes: Arc::default(),
            activity,
            retired,
        }))
    }

    /// Caller-driven share of the manager's queued retirements. The caller's own
    /// operation already succeeded; the queue logs each failure against its key.
    fn drain_retired(self: &Arc<Self>, own: bool) {
        let Some(retired) = self.retired.upgrade() else {
            return;
        };
        let _ = if own {
            retired.drain_pool(self)
        } else {
            retired.drain(RETIRED_DRAIN_BOUND)
        };
    }

    fn check_runtime(&self) -> PoolResult<()> {
        check_runtime(self.runtime)
    }

    /// Wakes every registered waiter after state locks are released.
    pub(super) fn wake_waiters(&self) -> PoolResult<()> {
        let state = lock(&self.state)?;
        for record in state.pending.values() {
            self.wakes.push(record.waker.clone());
        }
        drop(state);
        self.wakes.flush();
        Ok(())
    }

    pub(super) fn enable(&self, generation: u64) -> PoolResult<()> {
        let mut state = lock(&self.state)?;
        state.generation = generation;
        state.accepting = true;
        state.cancel = CancellationToken::new();
        Ok(())
    }

    pub(super) fn busy(&self) -> PoolResult<bool> {
        let state = lock(&self.state)?;
        Ok(state.demand != 0 || state.retiring != 0 || !state.pending.is_empty())
    }

    pub(super) fn settled(&self) -> PoolResult<bool> {
        let state = lock(&self.state)?;
        Ok(state.demand == 0 && state.retiring == 0)
    }

    #[cfg(test)]
    pub(super) fn counts(&self) -> (usize, usize, usize) {
        let state = lock(&self.state).unwrap();
        (state.demand, state.retiring, state.pending.len())
    }

    #[cfg(test)]
    pub(super) fn poison_state(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _state = self.state.lock().unwrap();
            panic!("pool state poison probe");
        }));
    }

    pub(super) fn inactive(&self) -> PoolResult<bool> {
        if self.busy()? {
            return Ok(false);
        }
        let mut empty = true;
        let mut failed = false;
        self.slots.retain(|slot, _| {
            match lock(&slot.cached) {
                Ok(cached) => empty &= cached.is_none(),
                Err(_) => failed = true,
            }
            true
        });
        if failed {
            return Err(PoolError::Internal {
                reason: "poisoned idle slot",
            });
        }
        Ok(empty)
    }

    pub(super) fn request(self: &Arc<Self>, control: AcquireControl) -> PoolResult<AcquireSlot<C>> {
        self.check_runtime()?;
        let state = lock(&self.state)?;
        Ok(AcquireSlot {
            pool: self.clone(),
            generation: state.generation,
            closed: Box::pin(state.cancel.clone().cancelled_owned()),
            cancelled: Box::pin(control.cancellation().clone().cancelled_owned()),
            deadline: Box::pin(tokio::time::sleep_until(control.deadline())),
            control,
            id: None,
        })
    }

    pub(super) fn maintain(
        self: &Arc<Self>,
        now: Instant,
        close: bool,
    ) -> PoolResult<Retirement<C>> {
        self.refresh(now, close, true, false)
    }

    pub(super) fn retire_cached_if_settled(
        self: &Arc<Self>,
        now: Instant,
    ) -> PoolResult<Option<Retirement<C>>> {
        let mut state = lock(&self.state)?;
        if state.demand != 0 || state.retiring != 0 || !state.pending.is_empty() {
            return Ok(None);
        }
        self.refresh_locked(&mut state, now, false, true, true)
            .map(Some)
    }

    fn refresh(
        self: &Arc<Self>,
        now: Instant,
        close: bool,
        prune_idle: bool,
        retire_all: bool,
    ) -> PoolResult<Retirement<C>> {
        let mut state = lock(&self.state)?;
        self.refresh_locked(&mut state, now, close, prune_idle, retire_all)
    }

    fn refresh_locked(
        self: &Arc<Self>,
        state: &mut State<C>,
        now: Instant,
        close: bool,
        prune_idle: bool,
        retire_all: bool,
    ) -> PoolResult<Retirement<C>> {
        let mut retirement = Retirement::new(self.clone(), state)?;
        if close {
            state.accepting = false;
            retirement.cancel = Some(state.cancel.clone());
        }
        self.reap(state, now, close, &mut retirement);
        if prune_idle {
            self.slots.retain(|slot, _| {
                match lock(&slot.cached) {
                    Ok(mut cached) => {
                        if cached.as_ref().is_some_and(|entry| {
                            close
                                || retire_all
                                || now.saturating_duration_since(entry.returned)
                                    >= self.config.idle_timeout()
                        }) {
                            retirement.clients.extend(cached.take());
                        }
                    }
                    Err(_) => {
                        state.accepting = false;
                        retirement.failed = true;
                        retirement.cancel = Some(state.cancel.clone());
                    }
                }
                true
            });
        }
        if !retirement.clients.is_empty() || !retirement.slots.is_empty() {
            state.retiring += 1;
            retirement.armed = true;
        }
        Ok(retirement)
    }

    fn reap(
        &self,
        state: &mut State<C>,
        now: Instant,
        close: bool,
        retirement: &mut Retirement<C>,
    ) {
        for record in state.pending.values_mut() {
            if record.failure.is_some() {
                continue;
            }
            let failure = if close {
                Some(Failure::Closed)
            } else if record.cancel.is_cancelled() {
                Some(Failure::Cancelled)
            } else if record.deadline <= now {
                Some(Failure::Timeout)
            } else {
                None
            };
            if let Some(failure) = failure {
                record.failure = Some(failure);
                self.wakes.push(record.waker.clone());
                if let Some(slot) = record.assigned.take() {
                    match lock(&slot.cached) {
                        Ok(mut cached) => {
                            if cached.as_ref().is_some_and(|entry| {
                                close
                                    || now.saturating_duration_since(entry.returned)
                                        >= self.config.idle_timeout()
                            }) {
                                retirement.clients.extend(cached.take());
                            }
                        }
                        Err(_) => {
                            state.accepting = false;
                            retirement.failed = true;
                            retirement.cancel = Some(state.cancel.clone());
                        }
                    }
                    retirement.slots.push(slot);
                } else {
                    // A pending get can own only semaphore bookkeeping: hooks
                    // cannot suspend, fail or carry physical work.
                    drop(record.get.take());
                    state.demand -= 1;
                }
            }
        }
    }

    fn finish_return(&self, slot: OwnedSlot<C>) -> PoolResult<()> {
        let mut state = lock(&self.state)?;
        drop(slot);
        state.demand -= 1;
        drop(state);
        self.activity.settled.notify_waiters();
        self.wakes.flush();
        Ok(())
    }
}

pub(super) struct Retirement<C: Send + 'static> {
    pool: Arc<PerKeyPool<C>>,
    generation: u64,
    clients: Vec<Cached<C>>,
    slots: Vec<OwnedSlot<C>>,
    cancel: Option<CancellationToken>,
    failed: bool,
    armed: bool,
}

impl<C: Send + 'static> Retirement<C> {
    fn new(pool: Arc<PerKeyPool<C>>, state: &mut State<C>) -> PoolResult<Self> {
        if state.retiring == usize::MAX {
            return Err(PoolError::Internal {
                reason: "retirement count overflow",
            });
        }
        Ok(Self {
            pool,
            generation: state.generation,
            clients: Vec::new(),
            slots: Vec::new(),
            cancel: None,
            failed: false,
            armed: false,
        })
    }

    fn return_slots(&mut self) -> PoolResult<()> {
        let mut state = lock(&self.pool.state)?;
        if !state.accepting || state.generation != self.generation {
            let mut poisoned = false;
            for slot in &mut self.slots {
                let cached = match slot.cached.get_mut() {
                    Ok(cached) => cached,
                    Err(error) => {
                        poisoned = true;
                        error.into_inner()
                    }
                };
                self.clients.extend(cached.take());
            }
            drop(state);
            if poisoned {
                tracing::error!("pool retirement discarded a poisoned cached client");
            }
            drop(std::mem::take(&mut self.clients));
            state = lock(&self.pool.state)?;
        }
        state.demand -= self.slots.len();
        drop(std::mem::take(&mut self.slots));
        if self.armed {
            state.retiring -= 1;
        }
        if self.armed && state.retiring == 0 {
            for record in state.pending.values() {
                self.pool.wakes.push(record.waker.clone());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn fail_for_test(&mut self) {
        self.failed = true;
    }

    /// Whether finishing this retirement destroys clients or returns slots.
    pub(super) fn destroys(&self) -> bool {
        self.armed
    }

    pub(super) fn finish(self) -> PoolResult<()> {
        let failed = self.failed;
        drop(self);
        if failed {
            Err(PoolError::Internal {
                reason: "poisoned idle slot",
            })
        } else {
            Ok(())
        }
    }
}

impl<C: Send + 'static> Drop for Retirement<C> {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        drop(std::mem::take(&mut self.clients));
        if let Err(error) = self.return_slots() {
            tracing::error!(%error, "pool retirement could not settle bookkeeping");
            drop(std::mem::take(&mut self.slots));
        }
        self.pool.activity.settled.notify_waiters();
        self.pool.wakes.flush();
    }
}

pub(super) struct AcquireSlot<C: Send + 'static> {
    pool: Arc<PerKeyPool<C>>,
    generation: u64,
    control: AcquireControl,
    closed: Pin<Box<WaitForCancellationFutureOwned>>,
    cancelled: Pin<Box<WaitForCancellationFutureOwned>>,
    deadline: Pin<Box<Sleep>>,
    id: Option<u64>,
}

impl<C: Send + 'static> Future for AcquireSlot<C> {
    type Output = PoolResult<SlotGuard<C>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Err(error) = this.pool.check_runtime() {
            return Poll::Ready(Err(error));
        }
        let _ = this.closed.as_mut().poll(cx);
        let _ = this.cancelled.as_mut().poll(cx);
        let _ = this.deadline.as_mut().poll(cx);
        let pool = this.pool.clone();
        let retirement = match pool.refresh(Instant::now(), false, false, false) {
            Ok(retirement) => retirement,
            Err(error) => return Poll::Ready(Err(error)),
        };
        if let Err(error) = retirement.finish() {
            return Poll::Ready(Err(error));
        }
        let mut state = match lock(&pool.state) {
            Ok(state) => state,
            Err(error) => return Poll::Ready(Err(error)),
        };
        let failure = if !state.accepting || state.generation != this.generation {
            Some(Failure::Closed)
        } else if this.control.cancellation().is_cancelled() {
            Some(Failure::Cancelled)
        } else if Instant::now() >= this.control.deadline() {
            Some(Failure::Timeout)
        } else {
            None
        };
        if let Some(failure) = failure {
            drop(state);
            return Poll::Ready(Err(failure.error()));
        }
        if this.id.is_none() {
            let max_size = pool.config.max_size().get();
            let queued = state.demand.saturating_sub(max_size);
            if state.demand >= max_size
                && pool
                    .config
                    .max_waiting()
                    .is_some_and(|limit| queued >= limit.get())
            {
                return Poll::Ready(Err(PoolError::WaitQueueFull));
            }
            let Some(next_id) = state.next_id.checked_add(1) else {
                return Poll::Ready(Err(PoolError::Internal {
                    reason: "request ID overflow",
                }));
            };
            let Some(demand) = state.demand.checked_add(1) else {
                return Poll::Ready(Err(PoolError::Internal {
                    reason: "demand count overflow",
                }));
            };
            let id = state.next_id;
            state.next_id = next_id;
            state.demand = demand;
            let slots = pool.slots.clone();
            state.pending.insert(
                id,
                Pending {
                    get: Some(Box::pin(tokio::task::unconstrained(async move {
                        slots.get().await
                    }))),
                    assigned: None,
                    deadline: this.control.deadline(),
                    cancel: this.control.cancellation().child_token(),
                    waker: cx.waker().clone(),
                    failure: None,
                },
            );
            this.id = Some(id);
        }
        let id = this.id.expect("registered request");
        let record = state.pending.get_mut(&id).expect("owned registration");
        record.waker = cx.waker().clone();
        if let Some(failure) = record.failure {
            state.pending.remove(&id);
            this.id = None;
            return Poll::Ready(Err(failure.error()));
        }
        let deferred = Waker::from(Arc::new(DeferredWake {
            batch: pool.wakes.clone(),
            target: cx.waker().clone(),
        }));
        let mut barrier = false;
        let outcome = match record.get.as_mut() {
            Some(get) => get.as_mut().poll(&mut Context::from_waker(&deferred)),
            None => Poll::Ready(Ok(record.assigned.take().expect("held grant"))),
        };
        let result = match outcome {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => {
                record.failure = Some(Failure::Internal);
                drop(record.get.take());
                state.demand -= 1;
                state.pending.remove(&id);
                this.id = None;
                Poll::Ready(Err(Failure::Internal.error()))
            }
            Poll::Ready(Ok(slot)) => {
                record.get = None;
                record.assigned = Some(slot);
                if state.retiring != 0 {
                    barrier = true;
                    Poll::Pending
                } else {
                    let mut record = state.pending.remove(&id).expect("owned registration");
                    let slot = record.assigned.take().expect("held grant");
                    this.id = None;
                    Poll::Ready(Ok(SlotGuard {
                        slot: Some(slot),
                        cached: None,
                        pool: pool.clone(),
                        generation: this.generation,
                        generation_cancel: state.cancel.clone(),
                        control: AcquireControl::new(
                            this.control.deadline(),
                            this.control.cancellation().clone(),
                        ),
                        published: false,
                    }))
                }
            }
        };
        drop(state);
        pool.wakes.flush();
        if barrier {
            // A queued generation settles its barrier only through callers; the
            // blocked waiter destroys its own key's queue entries and is woken.
            pool.drain_retired(true);
        }
        match result {
            Poll::Ready(Ok(mut guard)) => {
                let loaded = guard.load();
                Poll::Ready(loaded.map(|()| guard))
            }
            other => other,
        }
    }
}

impl<C: Send + 'static> Drop for AcquireSlot<C> {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else { return };
        let registration_cancel = match lock(&self.pool.state) {
            Ok(state) => state.pending.get(&id).map(|record| record.cancel.clone()),
            Err(error) => {
                tracing::error!(%error, "pool acquisition could not unregister");
                return;
            }
        };
        if let Some(cancel) = registration_cancel {
            cancel.cancel();
        }
        match self.pool.refresh(Instant::now(), false, false, false) {
            Ok(retirement) => drop(retirement),
            Err(error) => {
                tracing::error!(%error, "pool acquisition retirement failed");
                return;
            }
        }
        let removed = match lock(&self.pool.state) {
            Ok(mut state) => state.pending.remove(&id),
            Err(error) => {
                tracing::error!(%error, "pool acquisition could not unregister");
                return;
            }
        };
        drop(removed);
        self.pool.activity.settled.notify_waiters();
        self.pool.wakes.flush();
    }
}

/// Caller-owned capacity, not a ready SQL lease. Publication and clean return
/// must be wired after A3 initialization and A4 awaited quiescence.
pub(crate) struct SlotGuard<C: Send + 'static> {
    cached: Option<Cached<C>>,
    slot: Option<OwnedSlot<C>>,
    pool: Arc<PerKeyPool<C>>,
    generation: u64,
    generation_cancel: CancellationToken,
    control: AcquireControl,
    published: bool,
}

impl<C: Send + 'static> SlotGuard<C> {
    pub(super) fn runtime(&self) -> PoolResult<Id> {
        self.pool.check_runtime()?;
        Ok(self.pool.runtime)
    }

    fn load(&mut self) -> PoolResult<()> {
        self.cached = lock(&self.slot.as_ref().expect("owned slot").cached)?.take();
        if self.cached.as_ref().is_some_and(|entry| {
            Instant::now().saturating_duration_since(entry.returned)
                >= self.pool.config.idle_timeout()
        }) {
            drop(self.cached.take());
        }
        self.control.check(AcquireStage::Wait)?;
        Ok(())
    }

    pub(super) fn value(&self) -> Option<&C> {
        self.cached.as_ref().map(|entry| &entry.value)
    }

    pub(super) fn value_mut(&mut self) -> Option<&mut C> {
        self.cached.as_mut().map(|entry| &mut entry.value)
    }

    pub(super) fn take_value(&mut self) -> Option<C> {
        self.cached.take().map(|entry| entry.value)
    }

    pub(super) fn candidate_limit(&self) -> PoolResult<usize> {
        let _state = lock(&self.pool.state)?;
        let mut count = usize::from(self.cached.is_some());
        let mut failed = false;
        self.pool.slots.retain(|slot, _| {
            match lock(&slot.cached) {
                Ok(cached) => count += usize::from(cached.is_some()),
                Err(_) => failed = true,
            }
            true
        });
        if failed {
            return Err(PoolError::Internal {
                reason: "poisoned idle slot",
            });
        }
        Ok(count)
    }

    pub(super) async fn retry(self) -> PoolResult<Self> {
        let request = self.pool.request(AcquireControl::new(
            self.control.deadline(),
            self.control.cancellation().clone(),
        ))?;
        if request.generation != self.generation {
            return Err(PoolError::Closed);
        }
        drop(self);
        request.await
    }

    pub(super) fn install(&mut self, value: C) -> PoolResult<()> {
        if self.cached.is_some() {
            return Err(PoolError::Internal {
                reason: "capacity slot already contains a client",
            });
        }
        self.cached = Some(Cached {
            value,
            returned: Instant::now(),
        });
        Ok(())
    }

    pub(super) async fn run<T>(
        &mut self,
        stage: AcquireStage,
        work: impl Future<Output = PoolResult<T>>,
    ) -> PoolResult<T> {
        self.pool.check_runtime()?;
        if self.published {
            return Err(PoolError::Internal {
                reason: "published slot cannot perform acquisition work",
            });
        }
        let operation = self.control.run(stage, async {
            tokio::select! {
                biased;
                _ = self.generation_cancel.cancelled() => Err(PoolError::Closed),
                result = work => result,
            }
        });
        tokio::pin!(operation);
        let result = poll_fn(|cx| {
            if let Err(error) = self.pool.check_runtime() {
                return Poll::Ready(Err(error));
            }
            let state = match lock(&self.pool.state) {
                Ok(state) => state,
                Err(error) => return Poll::Ready(Err(error)),
            };
            if !state.accepting || state.generation != self.generation {
                return Poll::Ready(Err(PoolError::Closed));
            }
            drop(state);
            operation.as_mut().poll(cx)
        })
        .await;
        self.pool.check_runtime()?;
        let state = lock(&self.pool.state)?;
        if !state.accepting || state.generation != self.generation {
            return Err(PoolError::Closed);
        }
        self.control.check(stage)?;
        result
    }

    pub(super) fn publish(&mut self) -> PoolResult<()> {
        self.publish_checked(|_| Ok(()))
    }

    /// Runs `check` under the publication lock, after generation and deadline checks.
    pub(super) fn publish_checked(
        &mut self,
        check: impl FnOnce(&C) -> PoolResult<()>,
    ) -> PoolResult<()> {
        self.pool.check_runtime()?;
        let state = lock(&self.pool.state)?;
        if !state.accepting || state.generation != self.generation {
            return Err(PoolError::Closed);
        }
        self.control.check(AcquireStage::Delivery)?;
        let Some(cached) = self.cached.as_ref() else {
            return Err(PoolError::Internal {
                reason: "cannot publish an empty slot",
            });
        };
        if self.published {
            return Err(PoolError::Internal {
                reason: "slot has already been published",
            });
        }
        check(&cached.value)?;
        self.published = true;
        Ok(())
    }

    pub(super) fn token_refresh_margin(&self) -> Duration {
        self.pool.config.token_refresh_margin()
    }

    pub(super) fn cleanup_deadline(&self) -> PoolResult<Instant> {
        self.pool.check_runtime()?;
        Instant::now()
            .checked_add(self.pool.config.cleanup_timeout())
            .ok_or(PoolError::CleanupTimeout)
    }

    #[cfg(test)]
    pub(super) fn return_quiescent(self) -> PoolResult<()> {
        let deadline = self.cleanup_deadline()?;
        self.return_before(deadline)
    }

    pub(super) fn return_before(self, deadline: Instant) -> PoolResult<()> {
        self.shelve(Some(deadline))
    }

    /// Shelves an unused candidate without refreshing its idle age.
    pub(super) fn restore(self) -> PoolResult<()> {
        self.shelve(None)
    }

    fn shelve(mut self, deadline: Option<Instant>) -> PoolResult<()> {
        let expired = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        self.pool.check_runtime()?;
        let mut state = lock(&self.pool.state)?;
        if expired() {
            return Err(PoolError::CleanupTimeout);
        }
        if state.accepting && state.generation == self.generation {
            let mut shelf = lock(&self.slot.as_ref().expect("owned slot").cached)?;
            if expired() {
                return Err(PoolError::CleanupTimeout);
            }
            if let Some(mut cached) = self.cached.take() {
                if deadline.is_some() {
                    cached.returned = Instant::now();
                }
                *shelf = Some(cached);
            }
            drop(shelf);
            drop(self.slot.take());
            state.demand -= 1;
        }
        drop(state);
        self.pool.activity.settled.notify_waiters();
        self.pool.wakes.flush();
        Ok(())
    }
}

impl<C: Send + 'static> Drop for SlotGuard<C> {
    fn drop(&mut self) {
        drop(self.cached.take());
        if let Some(slot) = self.slot.take()
            && let Err(error) = self.pool.finish_return(slot)
        {
            tracing::error!(%error, "discarded pool slot could not settle bookkeeping");
        }
        // Every return path ends here, after all state locks are released.
        self.pool.drain_retired(false);
    }
}

#[cfg(test)]
mod tests;
