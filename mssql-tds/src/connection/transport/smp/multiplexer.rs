// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `[MC-SMP]` connection multiplexer and per-session async handle.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::task::AtomicWaker;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::driver::{SmpDriver, SmpDriverCmd};
use crate::connection::transport::smp::header::SMP_HEADER_SIZE;
use crate::connection::transport::smp::session::{
    SmpRecvGrowthPool, SmpRecvWindow, SmpSessionCore, SmpSessionState,
};
use crate::core::{CancelHandle, TdsResult};
use crate::error::{Error, TimeoutErrorType};

#[derive(Debug, Clone)]
pub(crate) enum FatalSmpError {
    Protocol(String),
    Closed(String),
    /// The physical stream failed a read, write or flush.
    Io(SharedIoError),
    /// A session whose request may still run on the server could not be settled,
    /// so the connection was ended rather than the session closed: a `FIN` then
    /// puts the server session in the kill state (spec-ambiguities.md, MC-SMP
    /// 3.1.4.4).
    Retired(String),
}

impl FatalSmpError {
    /// A protocol violation, keeping the message of the error that reports it:
    /// its `Display` would name the category a second time.
    pub(crate) fn protocol(error: Error) -> Self {
        match error {
            Error::ProtocolError(message) => Self::Protocol(message),
            other => Self::Protocol(other.to_string()),
        }
    }

    pub(crate) fn io(context: &'static str, error: std::io::Error) -> Self {
        Self::Io(SharedIoError {
            context,
            error: Arc::new(error),
        })
    }

    /// The error every session the failure ends reports. A stream failure keeps
    /// its `io::ErrorKind`, with the original error as its source, as on a plain
    /// connection.
    pub(crate) fn to_tds_error(&self) -> Error {
        match self {
            Self::Protocol(msg) => Error::ProtocolError(msg.clone()),
            Self::Closed(msg) | Self::Retired(msg) => Error::ConnectionClosed(msg.clone()),
            Self::Io(shared) => Error::Io(std::io::Error::new(shared.error.kind(), shared.clone())),
        }
    }
}

/// A physical stream I/O failure, shared by the errors of every session it ends.
#[derive(Debug, Clone)]
pub(crate) struct SharedIoError {
    context: &'static str,
    error: Arc<std::io::Error>,
}

impl std::fmt::Display for SharedIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.context, self.error)
    }
}

impl std::error::Error for SharedIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.error)
    }
}

/// Called once, when the physical transport fails, with a probe answering whether
/// a session retired the connection (see [`FatalSmpError::Retired`]). The probe
/// stays current after the failure is published: a session can retire the
/// connection after that, before its request releases its admission, so the hook
/// asks it under the lock that releases admissions.
type PhysicalFailureHook = Box<dyn Fn(&dyn Fn() -> bool) + Send + Sync>;

const RETIRED_MESSAGE: &str =
    "MARS connection retired: a session whose request may still run could not be settled";

/// Shared state for a single SMP session (`SID`).
pub(crate) struct SmpSessionEntry {
    pub(crate) sid: u16,
    pub(crate) core: Mutex<SmpSessionCore>,
    /// Waker of the session's single reader (the owning `NetworkTransport`), woken
    /// on inbound `DATA`/`FIN` and when the physical transport dies.
    pub(crate) recv_waker: AtomicWaker,
    pub(crate) send_window_notify: Notify,
}

impl std::fmt::Debug for SmpSessionEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmpSessionEntry")
            .field("sid", &self.sid)
            .finish()
    }
}

impl SmpSessionEntry {
    pub(crate) fn new(
        sid: u16,
        window: SmpRecvWindow,
        growth_pool: Arc<SmpRecvGrowthPool>,
    ) -> Self {
        Self {
            sid,
            core: Mutex::new(SmpSessionCore::new(sid, window, growth_pool)),
            recv_waker: AtomicWaker::new(),
            send_window_notify: Notify::new(),
        }
    }
}

/// Cancellation-safe RAII guard holding one reserved outbound `DATA` credit.
///
/// Transferred into `SmpDriverCmd::Data` atomically under `entry.core` lock.
/// Disarmed by `SmpDriver` when `stamp_data` decrements `reserved_sends`, or
/// explicitly on enqueue failure while holding the lock (preventing re-entrant
/// lock acquisition). If the driver drops queued commands on shutdown, `Drop`
/// releases the credit and wakes waiting senders.
pub(crate) struct SendCreditGuard {
    entry: Option<Arc<SmpSessionEntry>>,
}

impl SendCreditGuard {
    fn new(entry: Arc<SmpSessionEntry>) -> Self {
        Self { entry: Some(entry) }
    }

    pub(crate) fn disarm(&mut self) {
        self.entry = None;
    }
}

impl Drop for SendCreditGuard {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            {
                let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                core.release_reserved_send();
            }
            entry.send_window_notify.notify_waiters();
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionTable {
    pub(crate) entries: HashMap<u16, Arc<SmpSessionEntry>>,
    pub(crate) next_sid_hint: u16,
}

impl SessionTable {
    fn allocate_sid(&mut self) -> Option<u16> {
        // Scan all 65,536 SIDs starting from hint; never reuse a SID still present
        // in `entries` (including FinSent sessions awaiting peer FIN, MC-SMP 3.1.4.4).
        // Until the SIDs wrap, the hint is one past the highest SID opened, the only
        // new SID SQL Server accepts (spec-ambiguities.md, MC-SMP 3.3.2.2).
        let start = self.next_sid_hint;
        for offset in 0..=u16::MAX {
            let candidate = start.wrapping_add(offset);
            if !self.entries.contains_key(&candidate) {
                self.next_sid_hint = candidate.wrapping_add(1);
                return Some(candidate);
            }
        }
        None
    }
}

/// Shared state owned jointly by [`SmpMultiplexer`] and [`SmpDriver`].
pub(crate) struct SmpShared {
    pub(crate) dead: AtomicBool,
    pub(crate) fatal_error: Mutex<Option<FatalSmpError>>,
    pub(crate) sessions: Mutex<SessionTable>,
    on_physical_failure: Mutex<Option<PhysicalFailureHook>>,
    /// Set by [`SmpMultiplexer::abort`] and [`SmpSession::retire_connection`].
    /// Unlike a queued command, the driver sees it on its next poll even while a
    /// frame write is pending on the stream.
    abort_requested: AtomicBool,
    /// A session retired the connection ([`SmpSession::retire_connection`]),
    /// possibly after a failure was published.
    retire_requested: AtomicBool,
    /// Waker of the driver task, woken by an abort request.
    driver_waker: AtomicWaker,
}

impl SmpShared {
    pub(crate) fn new() -> Self {
        Self {
            dead: AtomicBool::new(false),
            fatal_error: Mutex::new(None),
            sessions: Mutex::new(SessionTable::default()),
            on_physical_failure: Mutex::new(None),
            abort_requested: AtomicBool::new(false),
            retire_requested: AtomicBool::new(false),
            driver_waker: AtomicWaker::new(),
        }
    }

    /// Asks the driver to abort the physical stream at its next poll.
    fn request_abort(&self) {
        self.abort_requested.store(true, Ordering::Release);
        self.driver_waker.wake();
    }

    /// Asks the driver to end the connection as [`FatalSmpError::Retired`], and
    /// marks it retired even when it already failed, so its failure hook never
    /// recovers it. It takes no lock, so it is safe from any `Drop`; the hook runs
    /// on the driver task.
    fn request_retire(&self) {
        self.retire_requested.store(true, Ordering::Release);
        self.request_abort();
    }

    /// Registers the driver's waker, then reports whether an abort was requested.
    pub(crate) fn poll_abort_requested(&self, cx: &Context<'_>) -> bool {
        self.driver_waker.register(cx.waker());
        self.abort_requested.load(Ordering::Acquire)
    }

    /// A session retired the connection (see [`Self::request_retire`]).
    pub(crate) fn retire_requested(&self) -> bool {
        self.retire_requested.load(Ordering::Acquire)
    }

    /// Dead once the driver failed, and already once an abort is requested, so
    /// nothing is sent, and no session is opened or closed with a `FIN`, while the
    /// driver catches up.
    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire) || self.abort_requested.load(Ordering::Acquire)
    }

    pub(crate) fn dead_error(&self) -> Error {
        self.fatal_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(FatalSmpError::to_tds_error)
            .unwrap_or_else(|| {
                Error::ConnectionClosed("SMP transport connection is closed".to_string())
            })
    }

    /// Marks the physical SMP transport dead, invokes any registered failure
    /// hook once, and wakes every session reader and writer.
    ///
    /// A failure published after a retirement was requested is reported as
    /// [`FatalSmpError::Retired`], whichever path publishes it (an abort, an end
    /// of stream, a write error). The hook does not take that from the error: its
    /// probe still answers a retirement requested after the failure is published.
    pub(crate) fn mark_dead(&self, error: FatalSmpError) {
        let error = if self.retire_requested() {
            FatalSmpError::Retired(RETIRED_MESSAGE.to_string())
        } else {
            error
        };
        self.fatal_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(error);

        let was_dead = self.dead.swap(true, Ordering::AcqRel);
        if !was_dead {
            let hook = self
                .on_physical_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(hook) = hook {
                hook(&|| self.retire_requested());
            }
        }

        let entries: Vec<Arc<SmpSessionEntry>> = {
            let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            table.entries.values().cloned().collect()
        };
        for entry in entries {
            entry.recv_waker.wake();
            entry.send_window_notify.notify_waiters();
        }
    }

    pub(crate) fn remove_sid(&self, sid: u16) {
        let mut table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table.entries.remove(&sid);
    }

    pub(crate) fn get_session(&self, sid: u16) -> Option<Arc<SmpSessionEntry>> {
        let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table.entries.get(&sid).cloned()
    }

    pub(crate) fn all_sessions(&self) -> Vec<Arc<SmpSessionEntry>> {
        let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table.entries.values().cloned().collect()
    }
}

/// Physical `[MC-SMP]` multiplexer running a single full-duplex [`SmpDriver`] task.
pub(crate) struct SmpMultiplexer {
    pub(crate) shared: Arc<SmpShared>,
    pub(crate) cmd_tx: mpsc::UnboundedSender<SmpDriverCmd>,
    runtime_handle: tokio::runtime::Handle,
    /// Receive window bounds of every session opened here.
    recv_window: SmpRecvWindow,
    /// Window growth shared by those sessions.
    growth_pool: Arc<SmpRecvGrowthPool>,
}

impl std::fmt::Debug for SmpMultiplexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmpMultiplexer")
            .field("dead", &self.is_dead())
            .finish()
    }
}

/// The last handle gone ends the driver. Dropping `cmd_tx` alone does not: the
/// driver sees a closed channel only between writes, so a write its peer stopped
/// reading would keep the task and the stream forever.
impl Drop for SmpMultiplexer {
    fn drop(&mut self) {
        self.shared.request_abort();
    }
}

impl SmpMultiplexer {
    /// Starts the background full-duplex [`SmpDriver`] owning `stream`. Sessions
    /// advertise `recv_window.base` packets of receive credit and grow towards
    /// `recv_window.max` while their readers keep up (see [`SmpSessionCore::new`]);
    /// a plain `u32` is a window that never grows. Must be called within an active
    /// Tokio runtime.
    pub(crate) fn start(
        stream: Box<dyn Stream>,
        recv_window: impl Into<SmpRecvWindow>,
    ) -> Arc<Self> {
        let recv_window = recv_window.into().clamped();
        let runtime_handle = tokio::runtime::Handle::current();
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let driver = SmpDriver::new(stream, Arc::clone(&shared), cmd_rx);
        runtime_handle.spawn(driver.run());

        Arc::new(Self {
            shared,
            cmd_tx,
            runtime_handle,
            recv_window,
            growth_pool: Arc::new(SmpRecvGrowthPool::new(recv_window.growth_pool_size())),
        })
    }

    /// Registers a one-shot callback fired atomically on the first physical
    /// transport failure (before waking sessions), with a probe answering whether
    /// a session retired the connection (see [`PhysicalFailureHook`]).
    pub(crate) fn set_on_physical_failure(
        &self,
        hook: impl Fn(&dyn Fn() -> bool) + Send + Sync + 'static,
    ) {
        let mut slot = self
            .shared
            .on_physical_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(Box::new(hook));
    }

    pub(crate) fn runtime_handle(&self) -> &tokio::runtime::Handle {
        &self.runtime_handle
    }

    /// Driver-published cached liveness (never peeks/reads the raw socket).
    pub(crate) fn is_dead(&self) -> bool {
        self.shared.is_dead()
    }

    pub(crate) fn dead_error(&self) -> Error {
        self.shared.dead_error()
    }

    /// Opens a new logical SMP session, allocating a unique SID and queueing `SYN`
    /// (`MC-SMP 3.3.2.2`).
    pub(crate) fn open_session(self: &Arc<Self>) -> TdsResult<SmpSession> {
        if self.is_dead() {
            return Err(self.dead_error());
        }

        let mut table = self
            .shared
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.is_dead() {
            return Err(self.dead_error());
        }
        let sid = table
            .allocate_sid()
            .ok_or_else(|| Error::UsageError("Exhausted all 65,536 SMP session IDs".to_string()))?;
        let entry = Arc::new(SmpSessionEntry::new(
            sid,
            self.recv_window,
            Arc::clone(&self.growth_pool),
        ));
        table.entries.insert(sid, Arc::clone(&entry));
        // Queued under the allocation lock so SYNs reach the wire in SID order: a
        // SYN that overtakes a lower new SID skips ahead, and SQL Server closes the
        // connection (spec-ambiguities.md, MC-SMP 3.3.2.2).
        if self
            .cmd_tx
            .send(SmpDriverCmd::Syn {
                entry: Arc::clone(&entry),
            })
            .is_err()
        {
            table.entries.remove(&sid);
            return Err(self.dead_error());
        }
        drop(table);

        Ok(SmpSession {
            mux: Arc::clone(self),
            entry,
            attention_outstanding: AtomicBool::new(false),
        })
    }

    /// Gracefully shuts down the SMP connection (`MC-SMP 3.1.4.5`): emits best-effort
    /// `FIN` frames on open sessions and shuts down the underlying stream.
    pub(crate) async fn shutdown(&self, graceful: bool) -> TdsResult<()> {
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SmpDriverCmd::Shutdown { graceful, done_tx })
            .is_err()
        {
            return Ok(());
        }
        match done_rx.await {
            Ok(res) => res,
            Err(_) => Ok(()),
        }
    }

    /// Synchronously aborts the physical transport without awaiting graceful
    /// shutdown, including while the driver is blocked writing a frame.
    pub(crate) fn abort(&self) {
        self.shared.mark_dead(FatalSmpError::Closed(
            "SMP transport connection aborted".to_string(),
        ));
        self.shared.request_abort();
    }

    /// Receive-window growth steps granted to this connection's sessions so far.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn window_growths(&self) -> u64 {
        self.growth_pool.grants()
    }

    #[cfg(test)]
    pub(crate) fn growth_pool_available(&self) -> u32 {
        self.growth_pool.available()
    }

    #[cfg(test)]
    pub(crate) fn active_sid_count(&self) -> usize {
        self.shared
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }
}

/// Handle to one logical SMP session (`SID`) multiplexed over [`SmpMultiplexer`].
#[derive(Debug)]
pub(crate) struct SmpSession {
    mux: Arc<SmpMultiplexer>,
    entry: Arc<SmpSessionEntry>,
    /// An ATTENTION was committed on this session and its acknowledgement has not
    /// been read. Atomic because the interrupted-read path sends ATTENTION through
    /// a clone of the session while the reader still borrows the transport.
    attention_outstanding: AtomicBool,
}

impl SmpSession {
    pub(crate) fn sid(&self) -> u16 {
        self.entry.sid
    }

    /// The multiplexer this session runs on, kept as a connection would keep it.
    #[cfg(test)]
    pub(crate) fn multiplexer(&self) -> Arc<SmpMultiplexer> {
        Arc::clone(&self.mux)
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.mux.is_dead()
    }

    pub(crate) fn attention_outstanding(&self) -> bool {
        self.attention_outstanding.load(Ordering::Acquire)
    }

    pub(crate) fn set_attention_outstanding(&self, outstanding: bool) {
        self.attention_outstanding
            .store(outstanding, Ordering::Release);
    }

    /// Ends the whole connection instead of closing this session, for a session
    /// whose request may still run on the server (see [`FatalSmpError::Retired`]),
    /// and marks it retired even when it already failed. Takes no lock: callable
    /// from any `Drop`.
    pub(crate) fn retire_connection(&self) {
        self.mux.shared.request_retire();
    }

    /// A session retired this session's connection.
    #[cfg(test)]
    pub(crate) fn connection_retired(&self) -> bool {
        self.mux.shared.retire_requested()
    }

    pub(crate) fn state(&self) -> SmpSessionState {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .state
    }

    /// The peer closed this session (`MC-SMP 3.1.5.1.3`), and every `DATA`
    /// packet it sent before its `FIN` was taken off the receive queue.
    pub(crate) fn ended_by_peer(&self) -> bool {
        let core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        core.state == SmpSessionState::FinReceived && core.recv_queue.is_empty()
    }

    /// True while this session holds receive-window growth borrowed from its
    /// connection's pool.
    pub(crate) fn holds_grown_window(&self) -> bool {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .holds_grown_window()
    }

    /// Frees the session's receive arena when nothing is queued for its reader.
    pub(crate) fn release_recv_arena(&self) {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release_recv_arena();
    }

    #[cfg(test)]
    pub(crate) fn recv_arena_capacity(&self) -> usize {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_arena_capacity()
    }

    /// Enqueues one SMP `DATA` packet after reserving send-window credit and
    /// awaits physical wire flush (`MC-SMP 3.1.4.3`, `3.1.5.2.1`).
    #[cfg(test)]
    pub(crate) async fn send_data(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        self.send_data_with_hook(payload, deadline, cancel, true, || {})
            .await
    }

    /// Enqueues one SMP `DATA` packet after reserving send-window credit, and
    /// invokes `on_enqueued` immediately after the packet is committed to
    /// `SmpDriver` (conservative dispatch boundary for `RESETCONNECTION`
    /// verification). With `await_write` it then awaits the physical wire flush
    /// (`MC-SMP 3.1.4.3`, `3.1.5.2.1`); without, it returns once the
    /// frame is committed; a failed write then fails the whole transport, which
    /// every later send and read reports.
    pub(crate) async fn send_data_with_hook(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
        await_write: bool,
        mut on_enqueued: impl FnMut(),
    ) -> TdsResult<()> {
        // Phase 1: wait for send credit and atomically enqueue under entry.core lock.
        let done_rx = loop {
            if cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
                return Err(Error::OperationCancelledError(
                    "SMP send cancelled before window credit acquired".to_string(),
                ));
            }
            if let Some(dl) = deadline
                && Instant::now() >= dl
            {
                return Err(Error::TimeoutError(TimeoutErrorType::String(
                    "Timed out waiting for SMP send window".to_string(),
                )));
            }

            // Credit is usually available, so try before registering for a wakeup.
            if let Enqueued::Committed(done_rx) =
                self.try_enqueue_data(payload, deadline, await_write, &mut on_enqueued)?
            {
                break done_rx;
            }
            let notified = self.entry.send_window_notify.notified();
            tokio::pin!(notified);
            // Registered before re-checking, so credit freed in between still wakes it.
            notified.as_mut().enable();
            if let Enqueued::Committed(done_rx) =
                self.try_enqueue_data(payload, deadline, await_write, &mut on_enqueued)?
            {
                break done_rx;
            }

            // Wait for window advancement, deadline, or cancellation.
            let wait_fut = async {
                match deadline {
                    Some(dl) => tokio::time::timeout_at(dl, notified.as_mut())
                        .await
                        .map_err(|_| {
                            Error::TimeoutError(TimeoutErrorType::String(
                                "Timed out waiting for SMP send window".to_string(),
                            ))
                        }),
                    None => {
                        notified.as_mut().await;
                        Ok(())
                    }
                }
            };

            match cancel {
                Some(handle) => {
                    tokio::select! {
                        biased;
                        _ = handle.cancel_token.cancelled() => {
                            return Err(Error::OperationCancelledError(
                                "SMP send cancelled while waiting for send window".to_string(),
                            ));
                        }
                        res = wait_fut => res?,
                    }
                }
                None => wait_fut.await?,
            }
        };
        let Some(done_rx) = done_rx else {
            return Ok(());
        };

        // Phase 2: await driver write completion (respecting deadline/cancel).
        // The driver finishes the atomic SMP frame even if we stop awaiting early.
        let await_done = async {
            match deadline {
                Some(dl) => match tokio::time::timeout_at(dl, done_rx).await {
                    Ok(Ok(Ok(()))) => Ok(()),
                    // The frame missed its own deadline, which is what failed it,
                    // whether this wait or the stall abort the deadline caused
                    // ended first.
                    _ if Instant::now() >= dl => {
                        Err(Error::TimeoutError(TimeoutErrorType::String(
                            "Timed out waiting for SMP frame write completion".to_string(),
                        )))
                    }
                    Ok(Ok(Err(error))) => Err(error),
                    Ok(Err(_)) | Err(_) => Err(self.mux.dead_error()),
                },
                None => match done_rx.await {
                    Ok(res) => res,
                    Err(_) => Err(self.mux.dead_error()),
                },
            }
        };

        match cancel {
            Some(handle) => {
                tokio::select! {
                    biased;
                    _ = handle.cancel_token.cancelled() => Err(Error::OperationCancelledError(
                        "SMP send cancelled while flushing frame".to_string(),
                    )),
                    res = await_done => res,
                }
            }
            None => await_done.await,
        }
    }

    /// Reserves send credit and enqueues `payload` as one `DATA` frame, atomically
    /// under the session lock so `FIN` cannot overtake it (`MC-SMP 3.1.4.3`).
    fn try_enqueue_data(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        await_write: bool,
        on_enqueued: &mut impl FnMut(),
    ) -> TdsResult<Enqueued> {
        let mut core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.mux.is_dead() {
            return Err(self.mux.dead_error());
        }
        if core.closing || core.state != SmpSessionState::Established {
            return Err(Error::ConnectionClosed(format!(
                "SMP session {} is closing or closed",
                self.entry.sid
            )));
        }
        if !core.try_reserve_send() {
            return Ok(Enqueued::NoCredit);
        }
        // The payload's only copy: the driver stamps the header slot in place and
        // writes this buffer as is.
        let mut frame = Vec::with_capacity(SMP_HEADER_SIZE + payload.len());
        frame.resize(SMP_HEADER_SIZE, 0);
        frame.extend_from_slice(payload);
        let (done_tx, done_rx) = if await_write {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let cmd = SmpDriverCmd::Data {
            entry: Arc::clone(&self.entry),
            frame,
            deadline,
            credit: SendCreditGuard::new(Arc::clone(&self.entry)),
            done_tx,
        };
        if let Err(send_err) = self.mux.cmd_tx.send(cmd) {
            // Release credit while holding the lock and disarm guard to avoid
            // re-entrant mutex lock on SendCreditGuard::drop.
            if let SmpDriverCmd::Data { mut credit, .. } = send_err.0 {
                credit.disarm();
            }
            core.release_reserved_send();
            drop(core);
            return Err(self.mux.dead_error());
        }
        drop(core);
        on_enqueued();
        Ok(Enqueued::Committed(done_rx))
    }

    /// Polls for the next non-empty received `DATA` payload (`MC-SMP 3.1.4.2`).
    ///
    /// Skips 0-byte `DATA` packets (`LENGTH == 16`, `MC-SMP 2.2.5`) without
    /// reporting EOF. Returns `Ready(Ok(None))` only after peer `FIN` is received
    /// and all queued `DATA` packets have been drained, and `Ready(Err(_))` once the
    /// physical transport is dead and nothing remains queued. On `Pending` the
    /// waker in `cx` is woken by the next inbound `DATA`/`FIN` or transport death.
    pub(crate) fn poll_recv_data(&self, cx: &mut Context<'_>) -> Poll<TdsResult<Option<Bytes>>> {
        if let ready @ Poll::Ready(_) = self.take_recv_data() {
            return ready;
        }
        // Register before re-checking: a packet queued after the first attempt
        // either shows up in the re-check or wakes the waker registered here.
        self.entry.recv_waker.register(cx.waker());
        self.take_recv_data()
    }

    /// One non-blocking receive attempt, without registering a waker.
    fn take_recv_data(&self) -> Poll<TdsResult<Option<Bytes>>> {
        loop {
            let (payload, should_ack) = {
                let mut core = self
                    .entry
                    .core
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match core.consume_recv_packet(Instant::now) {
                    Some(consumed) => consumed,
                    None if self.mux.is_dead() => return Poll::Ready(Err(self.mux.dead_error())),
                    None if matches!(
                        core.state,
                        SmpSessionState::FinReceived | SmpSessionState::Closed
                    ) =>
                    {
                        return Poll::Ready(Ok(None));
                    }
                    None => return Poll::Pending,
                }
            };
            if should_ack {
                let _ = self.mux.cmd_tx.send(SmpDriverCmd::Ack {
                    entry: Arc::clone(&self.entry),
                });
            }
            if !payload.is_empty() {
                return Poll::Ready(Ok(Some(payload)));
            }
        }
    }

    /// Non-blocking pop of the next non-empty received `DATA` payload; `Ok(None)`
    /// both when nothing is buffered and at EOF.
    #[cfg(test)]
    pub(crate) fn try_recv_data(&self) -> TdsResult<Option<Bytes>> {
        match self.take_recv_data() {
            Poll::Ready(result) => result,
            Poll::Pending => Ok(None),
        }
    }

    /// Reads the next non-empty `DATA` payload for this session; see
    /// [`Self::poll_recv_data`].
    #[cfg(test)]
    pub(crate) async fn recv_data(&self) -> TdsResult<Option<Bytes>> {
        std::future::poll_fn(|cx| self.poll_recv_data(cx)).await
    }

    /// Linearizes `FIN` behind all committed `DATA` on this SID without blocking
    /// (`MC-SMP 3.1.4.4`). Idempotent if already closing/closed.
    pub(crate) fn enqueue_fin(&self) -> Option<oneshot::Receiver<TdsResult<()>>> {
        let mut core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !core.mark_closing() {
            return None;
        }
        let (done_tx, done_rx) = oneshot::channel();
        let _ = self.mux.cmd_tx.send(SmpDriverCmd::Fin {
            entry: Arc::clone(&self.entry),
            done_tx,
        });
        drop(core);
        self.entry.send_window_notify.notify_waiters();
        Some(done_rx)
    }

    /// Sends `FIN` on this session and awaits wire flush (does not block for peer `FIN`,
    /// which is handled asynchronously by `SmpDriver` to recycle the SID).
    #[cfg(test)]
    pub(crate) async fn close(&self) -> TdsResult<()> {
        if let Some(done_rx) = self.enqueue_fin() {
            match done_rx.await {
                Ok(res) => res,
                Err(_) => Ok(()),
            }
        } else {
            Ok(())
        }
    }

    #[cfg(test)]
    pub(crate) fn recv_queue_len(&self) -> usize {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_queue
            .len()
    }
}

/// Outcome of one attempt to enqueue a `DATA` frame.
enum Enqueued {
    /// No send credit yet.
    NoCredit,
    /// Committed to the driver, with its write completion when one was requested.
    Committed(Option<oneshot::Receiver<TdsResult<()>>>),
}

impl Drop for SmpSession {
    fn drop(&mut self) {
        // Ensure a dropped SMP session always transitions out of Established so the
        // server can reclaim the session and return FIN to recycle its SID.
        if !self.mux.is_dead() {
            let _ = self.enqueue_fin();
        }
    }
}
