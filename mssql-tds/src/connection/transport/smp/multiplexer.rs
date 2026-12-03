// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `[MC-SMP]` connection multiplexer and per-session async handle.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::driver::{SmpDriver, SmpDriverCmd};
use crate::connection::transport::smp::session::{SmpSessionCore, SmpSessionState};
use crate::core::{CancelHandle, TdsResult};
use crate::error::{Error, TimeoutErrorType};

#[derive(Debug, Clone)]
pub(crate) enum FatalSmpError {
    Protocol(String),
    Closed(String),
    Timeout(String),
}

impl FatalSmpError {
    pub(crate) fn to_tds_error(&self) -> Error {
        match self {
            Self::Protocol(msg) => Error::ProtocolError(msg.clone()),
            Self::Closed(msg) => Error::ConnectionClosed(msg.clone()),
            Self::Timeout(msg) => Error::TimeoutError(TimeoutErrorType::String(msg.clone())),
        }
    }
}

/// Shared state for a single SMP session (`SID`).
pub(crate) struct SmpSessionEntry {
    pub(crate) sid: u16,
    pub(crate) core: Mutex<SmpSessionCore>,
    pub(crate) recv_notify: Notify,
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
    fn new(sid: u16) -> Self {
        Self {
            sid,
            core: Mutex::new(SmpSessionCore::new(sid)),
            recv_notify: Notify::new(),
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
    on_physical_failure: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl SmpShared {
    fn new() -> Self {
        Self {
            dead: AtomicBool::new(false),
            fatal_error: Mutex::new(None),
            sessions: Mutex::new(SessionTable::default()),
            on_physical_failure: Mutex::new(None),
        }
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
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
    pub(crate) fn mark_dead(&self, error: FatalSmpError) {
        let mut err_slot = self
            .fatal_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if err_slot.is_none() {
            *err_slot = Some(error);
        }
        drop(err_slot);

        let was_dead = self.dead.swap(true, Ordering::AcqRel);
        if !was_dead {
            let hook = self
                .on_physical_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }

        let entries: Vec<Arc<SmpSessionEntry>> = {
            let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            table.entries.values().cloned().collect()
        };
        for entry in entries {
            entry.recv_notify.notify_waiters();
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
}

impl std::fmt::Debug for SmpMultiplexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmpMultiplexer")
            .field("dead", &self.is_dead())
            .finish()
    }
}

impl SmpMultiplexer {
    /// Starts the background full-duplex [`SmpDriver`] owning `stream`.
    /// Must be called within an active Tokio runtime.
    pub(crate) fn start(stream: Box<dyn Stream>) -> Arc<Self> {
        let runtime_handle = tokio::runtime::Handle::current();
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let driver = SmpDriver::new(stream, Arc::clone(&shared), cmd_rx);
        runtime_handle.spawn(driver.run());

        Arc::new(Self {
            shared,
            cmd_tx,
            runtime_handle,
        })
    }

    /// Registers a one-shot callback fired atomically on the first physical
    /// transport failure (before waking sessions).
    pub(crate) fn set_on_physical_failure(&self, hook: impl Fn() + Send + Sync + 'static) {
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

        let entry = {
            let mut table = self
                .shared
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.is_dead() {
                return Err(self.dead_error());
            }
            let sid = table.allocate_sid().ok_or_else(|| {
                Error::UsageError("Exhausted all 65,536 SMP session IDs".to_string())
            })?;
            let entry = Arc::new(SmpSessionEntry::new(sid));
            table.entries.insert(sid, Arc::clone(&entry));
            entry
        };

        let (done_tx, _done_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SmpDriverCmd::Syn {
                entry: Arc::clone(&entry),
                done_tx,
            })
            .is_err()
        {
            self.shared.remove_sid(entry.sid);
            return Err(self.dead_error());
        }

        Ok(SmpSession {
            mux: Arc::clone(self),
            entry,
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

    /// Synchronously aborts the physical transport without awaiting graceful shutdown.
    pub(crate) fn abort(&self) {
        self.shared.mark_dead(FatalSmpError::Closed(
            "SMP transport connection aborted".to_string(),
        ));
        let _ = self.cmd_tx.send(SmpDriverCmd::Abort);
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
}

impl SmpSession {
    pub(crate) fn sid(&self) -> u16 {
        self.entry.sid
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.mux.is_dead()
    }

    pub(crate) fn state(&self) -> SmpSessionState {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .state
    }

    /// Enqueues one SMP `DATA` packet after reserving send-window credit and
    /// awaits physical wire flush (`MC-SMP 3.1.4.3`, `3.1.5.2.1`).
    pub(crate) async fn send_data(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        self.send_data_with_hook(payload, deadline, cancel, || {})
            .await
    }

    /// Same as [`Self::send_data`], invoking `on_enqueued` immediately after the
    /// packet is committed to `SmpDriver` (conservative dispatch boundary for
    /// `RESETCONNECTION` verification).
    pub(crate) async fn send_data_with_hook(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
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

            let notified = self.entry.send_window_notify.notified();
            tokio::pin!(notified);
            // Register waiter BEFORE checking lock to prevent lost wakeups.
            notified.as_mut().enable();

            {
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
                if core.try_reserve_send() {
                    let (done_tx, done_rx) = oneshot::channel();
                    let guard = SendCreditGuard::new(Arc::clone(&self.entry));
                    let cmd = SmpDriverCmd::Data {
                        entry: Arc::clone(&self.entry),
                        payload: Bytes::copy_from_slice(payload),
                        deadline,
                        credit: guard,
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
                    break done_rx;
                }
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

        // Phase 2: await driver write completion (respecting deadline/cancel).
        // The driver finishes the atomic SMP frame even if we stop awaiting early.
        let await_done = async {
            match deadline {
                Some(dl) => match tokio::time::timeout_at(dl, done_rx).await {
                    Ok(Ok(res)) => res,
                    Ok(Err(_)) => Err(self.mux.dead_error()),
                    Err(_) => Err(Error::TimeoutError(TimeoutErrorType::String(
                        "Timed out waiting for SMP frame write completion".to_string(),
                    ))),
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

    /// Non-blocking pop of the next non-empty received `DATA` payload.
    ///
    /// Consumes and ACKs any leading 0-byte `DATA` payloads without signaling EOF.
    /// Returns `Ok(None)` when no payload is immediately buffered (does not distinguish
    /// EOF — callers fall back to `recv_data().await`).
    pub(crate) fn try_recv_data(&self) -> TdsResult<Option<Bytes>> {
        loop {
            let (payload_opt, should_ack) = {
                let mut core = self
                    .entry
                    .core
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match core.consume_recv_packet() {
                    Some((payload, ack)) => (Some(payload), ack),
                    None => {
                        if self.mux.is_dead() {
                            return Err(self.mux.dead_error());
                        }
                        (None, false)
                    }
                }
            };
            if should_ack {
                let _ = self.mux.cmd_tx.send(SmpDriverCmd::Ack {
                    entry: Arc::clone(&self.entry),
                });
            }
            match payload_opt {
                Some(payload) if payload.is_empty() => continue, // MC-SMP 2.2.5: 0-byte DATA != EOF
                Some(payload) => return Ok(Some(payload)),
                None => return Ok(None),
            }
        }
    }

    /// Reads the next non-empty `DATA` payload for this session (`MC-SMP 3.1.4.2`).
    ///
    /// Skips 0-byte `DATA` packets (`LENGTH == 16`) without reporting EOF.
    /// Returns `Ok(None)` only after peer `FIN` is received and all queued
    /// `DATA` packets have been drained.
    pub(crate) async fn recv_data(&self) -> TdsResult<Option<Bytes>> {
        loop {
            let notified = self.entry.recv_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (action, should_ack) = {
                let mut core = self
                    .entry
                    .core
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some((payload, ack)) = core.consume_recv_packet() {
                    (RecvAction::Payload(payload), ack)
                } else if self.mux.is_dead() {
                    return Err(self.mux.dead_error());
                } else if matches!(
                    core.state,
                    SmpSessionState::FinReceived | SmpSessionState::Closed
                ) {
                    (RecvAction::Eof, false)
                } else {
                    (RecvAction::Wait, false)
                }
            };

            if should_ack {
                let _ = self.mux.cmd_tx.send(SmpDriverCmd::Ack {
                    entry: Arc::clone(&self.entry),
                });
            }

            match action {
                RecvAction::Payload(payload) if payload.is_empty() => continue,
                RecvAction::Payload(payload) => return Ok(Some(payload)),
                RecvAction::Eof => return Ok(None),
                RecvAction::Wait => notified.as_mut().await,
            }
        }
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

enum RecvAction {
    Payload(Bytes),
    Eof,
    Wait,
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
