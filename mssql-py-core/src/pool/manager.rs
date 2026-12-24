// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::{Future, poll_fn};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicUsize, Ordering},
};
use std::task::Poll;
use std::time::Duration;

use tokio::runtime::{Handle, Id};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::config::PoolConfig;
use super::connection::{OpenedConnection, PoolKey};
use super::control::AcquireControl;
use super::error::{AcquireStage, PoolError, PoolResult};
use super::lifecycle::{AcquireSlot, PerKeyPool, Retirement, SlotGuard, lock};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lifecycle {
    Disabled,
    Enabled,
    ShuttingDown,
    Closed,
}

pub(super) fn check_runtime(expected: Id) -> PoolResult<()> {
    if Handle::try_current().is_ok_and(|current| current.id() == expected) {
        Ok(())
    } else {
        Err(PoolError::InvalidRequest {
            field: "runtime",
            reason: "operation requires the owning Tokio runtime",
        })
    }
}

#[derive(Default)]
pub(super) struct Activity {
    in_flight: AtomicUsize,
    pub(super) settled: Notify,
}

struct Admission(Arc<Activity>);

impl Drop for Admission {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.0.settled.notify_waiters();
    }
}

struct State<C: Send + 'static> {
    lifecycle: Lifecycle,
    generation: u64,
    config: PoolConfig,
    pools: HashMap<PoolKey, Arc<PerKeyPool<C>>>,
    exact_families: HashMap<Box<[u8]>, HashSet<PoolKey>>,
    last_sweep: Instant,
}

impl<C: Send + 'static> State<C> {
    fn insert_pool(&mut self, key: PoolKey, pool: Arc<PerKeyPool<C>>) {
        if let Some(family) = key.exact_token_family() {
            self.exact_families
                .entry(family.into())
                .or_default()
                .insert(key.clone());
        }
        self.pools.insert(key, pool);
    }

    fn remove_pool(&mut self, key: &PoolKey) -> Option<Arc<PerKeyPool<C>>> {
        let pool = self.pools.remove(key)?;
        if let Some(family) = key.exact_token_family() {
            let remove_family = self.exact_families.get_mut(family).is_some_and(|keys| {
                keys.remove(key);
                keys.is_empty()
            });
            if remove_family {
                self.exact_families.remove(family);
            }
        }
        Some(pool)
    }
}

/// Removes a retired key only if it is still the indexed pool, unclaimed by
/// other owners and empty. The caller's clone is the one extra reference.
fn remove_retired<C: Send + 'static>(
    state: &Mutex<State<C>>,
    key: &PoolKey,
    pool: &Arc<PerKeyPool<C>>,
) -> PoolResult<Option<Arc<PerKeyPool<C>>>> {
    let mut state = lock(state)?;
    let current = state
        .pools
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, pool));
    if current && Arc::strong_count(pool) == 2 && pool.inactive()? {
        Ok(state.remove_pool(key))
    } else {
        Ok(None)
    }
}

/// Most queued retired generations one caller operation destroys. One generation
/// holds at most one key's idle clients, so at most `max_size` local drops, the
/// same synchronous disposal that the selected-key prune already performs at
/// every admission. Production drops are non-blocking: the TDS transport is
/// released without a TLS close or graceful logout. Admission and return
/// each drain one, so a checkout settles two generations while a rotation
/// normally retires one; disable and shutdown drain any remainder.
pub(super) const RETIRED_DRAIN_BOUND: usize = 1;

struct Queued<C: Send + 'static> {
    key: PoolKey,
    pool: Arc<PerKeyPool<C>>,
    retirement: Retirement<C>,
}

/// Retirement order indexed by owner identity. Ordered draining and removing
/// one owner's entries touch only those entries; nothing is scanned or rebuilt.
struct Fifo<T> {
    next: u64,
    entries: BTreeMap<u64, (usize, T)>,
    owners: BTreeSet<(usize, u64)>,
    /// Entries removed so far, so tests can bound the work without timing.
    #[cfg(test)]
    touched: usize,
}

impl<T> Fifo<T> {
    fn new() -> Self {
        Self {
            next: 0,
            entries: BTreeMap::new(),
            owners: BTreeSet::new(),
            #[cfg(test)]
            touched: 0,
        }
    }

    fn push(&mut self, owner: usize, value: T) -> PoolResult<()> {
        let sequence = self.next;
        self.next = sequence.checked_add(1).ok_or(PoolError::Internal {
            reason: "retirement sequence overflow",
        })?;
        self.entries.insert(sequence, (owner, value));
        self.owners.insert((owner, sequence));
        Ok(())
    }

    fn pop_front(&mut self, limit: usize) -> Vec<T> {
        let mut batch = Vec::new();
        while batch.len() < limit {
            let Some((sequence, (owner, value))) = self.entries.pop_first() else {
                break;
            };
            self.owners.remove(&(owner, sequence));
            #[cfg(test)]
            {
                self.touched += 1;
            }
            batch.push(value);
        }
        batch
    }

    /// Removes `owner`'s entries in retirement order, leaving others in place.
    fn take(&mut self, owner: usize) -> Vec<T> {
        let sequences: Vec<_> = self
            .owners
            .range((owner, 0)..=(owner, u64::MAX))
            .map(|&(_, sequence)| sequence)
            .collect();
        let mut batch = Vec::with_capacity(sequences.len());
        for sequence in sequences {
            self.owners.remove(&(owner, sequence));
            if let Some((_, value)) = self.entries.remove(&sequence) {
                #[cfg(test)]
                {
                    self.touched += 1;
                }
                batch.push(value);
            }
        }
        batch
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.values().map(|(_, value)| value)
    }
}

/// A queued entry's `Arc` keeps its pool alive, so the address cannot be reused
/// while the pool still has an entry.
fn identity<C: Send + 'static>(pool: &Arc<PerKeyPool<C>>) -> usize {
    Arc::as_ptr(pool).addr()
}

/// Manager-owned queue of retired exact-token generations. Each entry keeps its
/// armed retirement, and therefore the key's barrier and shutdown accounting,
/// until a caller-driven operation destroys it. Nothing is spawned. The queue
/// lock is a leaf: it is never held while taking manager or pool locks, and
/// destruction runs after it is released.
pub(super) struct Retired<C: Send + 'static> {
    queue: Mutex<Fifo<Queued<C>>>,
    state: Weak<Mutex<State<C>>>,
}

impl<C: Send + 'static> Retired<C> {
    fn queue(&self) -> PoolResult<std::sync::MutexGuard<'_, Fifo<Queued<C>>>> {
        lock(&self.queue).inspect_err(|error| {
            tracing::error!(%error, "pool retirement queue failed");
        })
    }

    fn push(&self, entries: Vec<Queued<C>>) -> PoolResult<()> {
        if !entries.is_empty() {
            let mut queue = self.queue()?;
            for entry in entries {
                queue.push(identity(&entry.pool), entry)?;
            }
        }
        Ok(())
    }

    /// Destroys up to `limit` queued generations in retirement order.
    pub(super) fn drain(&self, limit: usize) -> PoolResult<()> {
        let batch = self.queue()?.pop_front(limit);
        self.settle(batch)
    }

    fn drain_all(&self) -> PoolResult<()> {
        self.drain(usize::MAX)
    }

    /// Destroys `pool`'s queued generations for a caller blocked on its barrier.
    pub(super) fn drain_pool(&self, pool: &Arc<PerKeyPool<C>>) -> PoolResult<()> {
        self.drain_owner(identity(pool))
    }

    fn drain_owner(&self, owner: usize) -> PoolResult<()> {
        let batch = self.queue()?.take(owner);
        self.settle(batch)
    }

    fn is_empty(&self) -> PoolResult<bool> {
        Ok(self.queue()?.len() == 0)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.queue.lock().unwrap().len()
    }

    /// Logs each failure against its key, so callers that proceed after a drain
    /// lose no diagnostics; the last failure is still returned for closure.
    fn settle(&self, batch: Vec<Queued<C>>) -> PoolResult<()> {
        let mut error = None;
        for Queued {
            key,
            pool,
            retirement,
        } in batch
        {
            if let Err(failure) = retirement.finish() {
                tracing::error!(%failure, ?key, "queued pool retirement failed");
                error = Some(failure);
            }
            if let Some(state) = self.state.upgrade() {
                match remove_retired(&state, &key, &pool) {
                    Ok(removed) => drop(removed),
                    Err(failure) => {
                        tracing::error!(%failure, ?key, "retired pool key could not be removed");
                        error = Some(failure);
                    }
                }
            }
        }
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// Pure Rust lifecycle manager. The default payload owns a TDS client by value;
/// generic payloads let tests instrument destruction without protocol I/O.
pub(crate) struct AsyncPoolManager<C: Send + 'static = OpenedConnection> {
    state: Arc<Mutex<State<C>>>,
    retired: Arc<Retired<C>>,
    activity: Arc<Activity>,
    runtime: Handle,
    /// Runs after a rotation arms its barrier but before it publishes the entry.
    #[cfg(test)]
    before_publish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl<C: Send + 'static> AsyncPoolManager<C> {
    pub(crate) fn new(config: PoolConfig) -> PoolResult<Self> {
        let runtime = Handle::try_current().map_err(|_| PoolError::InvalidRequest {
            field: "runtime",
            reason: "construction requires the owning Tokio runtime",
        })?;
        let state = Arc::new(Mutex::new(State {
            lifecycle: Lifecycle::Disabled,
            generation: 0,
            config,
            pools: HashMap::new(),
            exact_families: HashMap::new(),
            last_sweep: Instant::now(),
        }));
        Ok(Self {
            retired: Arc::new(Retired {
                queue: Mutex::new(Fifo::new()),
                state: Arc::downgrade(&state),
            }),
            state,
            activity: Arc::default(),
            runtime,
            #[cfg(test)]
            before_publish: Mutex::default(),
        })
    }

    fn check_runtime(&self) -> PoolResult<()> {
        check_runtime(self.runtime.id())
    }

    pub(crate) fn enable(&self, config: PoolConfig) -> PoolResult<()> {
        let mut removed = Vec::new();
        let mut state = lock(&self.state)?;
        if matches!(state.lifecycle, Lifecycle::ShuttingDown | Lifecycle::Closed) {
            return Err(PoolError::Closed);
        }
        if state.lifecycle == Lifecycle::Enabled {
            return if state.config == config {
                Ok(())
            } else {
                Err(PoolError::InvalidConfig {
                    field: "configuration",
                    reason: "cannot change configuration while enabled",
                })
            };
        }
        if state.config != config {
            if self.activity.in_flight.load(Ordering::SeqCst) != 0 {
                return Err(PoolError::InvalidConfig {
                    field: "configuration",
                    reason: "acquisitions are still in flight",
                });
            }
            for pool in state.pools.values() {
                if pool.busy()? || Arc::strong_count(pool) != 1 || !pool.inactive()? {
                    return Err(PoolError::InvalidConfig {
                        field: "configuration",
                        reason: "old pool resources have not settled",
                    });
                }
            }
            removed.extend(state.pools.drain().map(|(_, pool)| pool));
            state.exact_families.clear();
        }
        let generation = state.generation.checked_add(1).ok_or(PoolError::Internal {
            reason: "generation overflow",
        })?;
        for pool in state.pools.values() {
            pool.enable(generation)?;
        }
        state.config = config;
        state.generation = generation;
        state.lifecycle = Lifecycle::Enabled;
        drop(state);
        drop(removed);
        Ok(())
    }

    fn stop(&self, terminal: bool) -> PoolResult<()> {
        let mut retirements = Vec::new();
        let mut state = lock(&self.state)?;
        if terminal {
            if state.lifecycle != Lifecycle::Closed {
                state.lifecycle = Lifecycle::ShuttingDown;
            }
        } else if state.lifecycle == Lifecycle::Enabled {
            state.lifecycle = Lifecycle::Disabled;
        }
        let mut error = None;
        for pool in state.pools.values() {
            match pool.maintain(Instant::now(), true) {
                Ok(retirement) => retirements.push(retirement),
                Err(failure) => error = Some(failure),
            }
        }
        drop(state);
        for retirement in retirements {
            if let Err(failure) = retirement.finish() {
                error = Some(failure);
            }
        }
        if let Err(failure) = self.retired.drain_all() {
            error = Some(failure);
        }
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(crate) fn disable(&self) {
        if let Err(error) = self.stop(false) {
            tracing::error!(%error, "pool disable failed; poisoned pools cannot admit work");
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        match lock(&self.state) {
            Ok(state) => state.lifecycle == Lifecycle::Enabled,
            Err(error) => {
                tracing::error!(%error, "pool status failed");
                false
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn reserve(
        &self,
        key: PoolKey,
        control: AcquireControl,
    ) -> PoolResult<Option<SlotGuard<C>>> {
        self.reserve_checked(key, control, |_| Ok(())).await
    }

    /// Reserves capacity only; session acquisition initializes before publication.
    /// `eligible` receives the effective token refresh margin and runs at enabled
    /// admission, before family retirement or demand registration.
    pub(super) async fn reserve_checked(
        &self,
        key: PoolKey,
        control: AcquireControl,
        eligible: impl FnOnce(Duration) -> PoolResult<()>,
    ) -> PoolResult<Option<SlotGuard<C>>> {
        self.check_runtime()?;
        control.check(AcquireStage::Admission)?;
        // Another key's failed retirement is already logged against that key and
        // must not fail this caller, matching the return path.
        let _ = self.retired.drain(RETIRED_DRAIN_BOUND);
        let Some((request, admission)) = self.admit(key, control, eligible)? else {
            return Ok(None);
        };
        let result = request.await.map(Some);
        drop(admission);
        result
    }

    fn admit(
        &self,
        key: PoolKey,
        control: AcquireControl,
        eligible: impl FnOnce(Duration) -> PoolResult<()>,
    ) -> PoolResult<Option<(AcquireSlot<C>, Admission)>> {
        let mut retirements = Vec::new();
        let mut keyed_retirements = Vec::new();
        let mut evicted = Vec::new();
        let mut preparation_error = None;
        let admission;
        let mut state = lock(&self.state)?;
        match state.lifecycle {
            Lifecycle::Disabled => return Ok(None),
            Lifecycle::ShuttingDown | Lifecycle::Closed => return Err(PoolError::Closed),
            Lifecycle::Enabled => {}
        }
        let admitted = state.generation;
        eligible(state.config.token_refresh_margin())?;
        self.activity.in_flight.fetch_add(1, Ordering::SeqCst);
        admission = Admission(self.activity.clone());
        let now = Instant::now();
        let mut exact_candidates = Vec::new();
        if let Some(family) = key.exact_token_family() {
            for other_key in state
                .exact_families
                .get(family)
                .into_iter()
                .flatten()
                .filter(|other| **other != key)
            {
                let pool = state.pools.get(other_key).ok_or(PoolError::Internal {
                    reason: "exact-token family index is inconsistent",
                })?;
                if !pool.busy()? {
                    exact_candidates.push(other_key.clone());
                }
            }
        }
        let interval = state.config.idle_timeout().max(Duration::from_secs(1));
        if now.saturating_duration_since(state.last_sweep) >= interval {
            let mut inactive = Vec::new();
            let skipped: HashSet<&PoolKey> = exact_candidates.iter().collect();
            for (other_key, pool) in &state.pools {
                if skipped.contains(other_key) {
                    continue;
                }
                if *other_key != key {
                    if Arc::strong_count(pool) == 1 && pool.inactive()? {
                        inactive.push(other_key.clone());
                    } else {
                        retirements.push(pool.maintain(now, false)?);
                    }
                }
            }
            for victim in inactive {
                evicted.extend(state.remove_pool(&victim));
            }
            state.last_sweep = now;
        }
        let pool = match state.pools.get(&key) {
            Some(pool) => pool.clone(),
            None => {
                let pool = PerKeyPool::new(
                    state.config.clone(),
                    state.generation,
                    self.activity.clone(),
                    self.runtime.id(),
                    Arc::downgrade(&self.retired),
                )?;
                state.insert_pool(key.clone(), pool.clone());
                pool
            }
        };
        let request = pool.request(control)?;
        retirements.push(pool.maintain(now, false)?);
        // Keep one settled generation; busy generations remain tracked until a
        // later admission can retire them.
        for victim in exact_candidates {
            if let Some(pool) = state.pools.get(&victim) {
                let retirement = match pool.retire_cached_if_settled(now) {
                    Ok(Some(retirement)) => retirement,
                    Ok(None) => continue,
                    Err(error) => {
                        preparation_error = Some(error);
                        break;
                    }
                };
                keyed_retirements.push((victim, pool.clone(), retirement));
            }
        }
        drop(state);
        let mut error = preparation_error;
        let mut queued = Vec::new();
        let mut emptied = Vec::new();
        for (key, pool, retirement) in keyed_retirements {
            if retirement.destroys() {
                queued.push(Queued {
                    key,
                    pool,
                    retirement,
                });
            } else {
                if let Err(failure) = retirement.finish() {
                    error = Some(failure);
                }
                emptied.push((key, pool));
            }
        }
        // Retired generations wait for later caller-driven operations, so this
        // admission does not wait for old-token clients to close.
        let published: Vec<_> = queued.iter().map(|entry| entry.pool.clone()).collect();
        let owners: Vec<_> = published.iter().map(identity).collect();
        #[cfg(test)]
        {
            let hook = self.before_publish.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        if let Err(failure) = self.retired.push(queued) {
            error = Some(failure);
        }
        // A same-key waiter may have met the armed barrier before publication and
        // found nothing to drain; wake it so it drains the published entry.
        for pool in published {
            if let Err(failure) = pool.wake_waiters() {
                error = Some(failure);
            }
        }
        // Disable or shutdown may have drained the queue before this publication,
        // possibly followed by a same-configuration re-enable. Checking after it
        // means either closure drains the entry or this caller does, so a closed
        // admission cannot strand retired clients. Only this admission's entries
        // are drained: any other closed admission settles its own.
        let closed = lock(&self.state)
            .map(|state| state.lifecycle != Lifecycle::Enabled || state.generation != admitted);
        match closed {
            Ok(true) => {
                for owner in owners {
                    if let Err(failure) = self.retired.drain_owner(owner) {
                        error = Some(failure);
                    }
                }
            }
            Ok(false) => {}
            Err(failure) => error = Some(failure),
        }
        for retirement in retirements {
            if let Err(failure) = retirement.finish() {
                error = Some(failure);
            }
        }
        for (key, pool) in emptied {
            match remove_retired(&self.state, &key, &pool) {
                Ok(removed) => evicted.extend(removed),
                Err(failure) => error = Some(failure),
            }
        }
        if let Some(error) = error {
            return Err(error);
        }
        drop(evicted);
        Ok(Some((request, admission)))
    }

    pub(crate) async fn shutdown(&self) -> PoolResult<()> {
        self.check_runtime()?;
        let timeout = lock(&self.state)?.config.shutdown_timeout();
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(PoolError::InvalidConfig {
                field: "shutdown_timeout",
                reason: "exceeds the monotonic clock range",
            })?;
        self.stop(true)?;
        loop {
            let settled = self.activity.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            // An admission that raced closure may still have queued a generation.
            self.retired.drain_all()?;
            let complete = {
                let mut state = lock(&self.state)?;
                let mut complete = self.activity.in_flight.load(Ordering::SeqCst) == 0
                    && self.retired.is_empty()?;
                for pool in state.pools.values() {
                    complete &= pool.settled()?;
                }
                if Instant::now() >= deadline {
                    return Err(PoolError::ShutdownTimeout);
                }
                if complete {
                    state.lifecycle = Lifecycle::Closed;
                }
                complete
            };
            if complete {
                return Ok(());
            }
            let wait = tokio::time::timeout_at(deadline, settled);
            tokio::pin!(wait);
            poll_fn(|cx| {
                if let Err(error) = self.check_runtime() {
                    return Poll::Ready(Err(error));
                }
                wait.as_mut()
                    .poll(cx)
                    .map(|result| result.map_err(|_| PoolError::ShutdownTimeout))
            })
            .await?;
        }
    }
}

impl<C: Send + 'static> Drop for AsyncPoolManager<C> {
    fn drop(&mut self) {
        self.disable();
    }
}

#[cfg(test)]
mod tests;
