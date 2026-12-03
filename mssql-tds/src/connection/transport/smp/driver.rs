// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Single-task full-duplex `[MC-SMP]` I/O driver (`SmpDriver`).
//!
//! Owns `Box<dyn Stream>` exclusively and progresses inbound reads and outbound
//! writes in one `poll_fn` loop with:
//! - Strict 3-state write machine (`Idle -> Writing -> Flushing`) so `poll_flush`
//!   never interrupts a pending `poll_write` (required by `SchannelTlsStream`),
//! - Bounded per-poll work budget (`MAX_FRAMES_PER_POLL`) for `current_thread` fairness,
//! - Bounded-chunk inbound payload reading (`SMP_READ_CHUNK_SIZE`) after header validation,
//! - Write-stall watchdog aborting wedged physical streams past active deadlines.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use tokio::io::ReadBuf;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, Sleep};
use tracing::{debug, trace, warn};

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::header::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
use crate::connection::transport::smp::multiplexer::{
    FatalSmpError, SendCreditGuard, SmpSessionEntry, SmpShared,
};
use crate::core::TdsResult;
use crate::error::Error;

/// Maximum frames processed per direction per `poll_fn` tick before self-waking.
const MAX_FRAMES_PER_POLL: usize = 8;

/// Chunk size bound for incremental inbound SMP payload reads.
const SMP_READ_CHUNK_SIZE: usize = 32 * 1024;

pub(crate) enum SmpDriverCmd {
    Syn {
        entry: Arc<SmpSessionEntry>,
        done_tx: oneshot::Sender<TdsResult<()>>,
    },
    Data {
        entry: Arc<SmpSessionEntry>,
        payload: Bytes,
        deadline: Option<Instant>,
        credit: SendCreditGuard,
        done_tx: oneshot::Sender<TdsResult<()>>,
    },
    Ack {
        entry: Arc<SmpSessionEntry>,
    },
    Fin {
        entry: Arc<SmpSessionEntry>,
        done_tx: oneshot::Sender<TdsResult<()>>,
    },
    Shutdown {
        graceful: bool,
        done_tx: oneshot::Sender<TdsResult<()>>,
    },
    Abort,
}

enum ReadState {
    Header {
        buf: [u8; SMP_HEADER_SIZE],
        filled: usize,
    },
    Payload {
        header: SmpHeader,
        payload: BytesMut,
        remaining: usize,
    },
}

enum WriteState {
    Idle,
    /// Calling `poll_write` ONLY until `cursor == buf.len()`. Never calls
    /// `poll_flush` in this state (`SchannelTlsStream` duplicate-plaintext invariant).
    Writing {
        buf: Vec<u8>,
        cursor: usize,
        deadline: Option<Instant>,
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
    /// All bytes accepted by `poll_write`; now flushing transport buffers.
    Flushing {
        deadline: Option<Instant>,
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
    /// Graceful shutdown: all best-effort FINs flushed, calling `poll_shutdown`.
    ShuttingDown {
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
}

pub(crate) struct SmpDriver {
    stream: Box<dyn Stream>,
    shared: Arc<SmpShared>,
    cmd_rx: mpsc::UnboundedReceiver<SmpDriverCmd>,
    read_state: ReadState,
    read_scratch: Vec<u8>,
    write_state: WriteState,
    /// Best-effort FIN frames queued during graceful shutdown before `poll_shutdown`.
    shutdown_fins: VecDeque<[u8; SMP_HEADER_SIZE]>,
    pending_shutdown_done: Option<oneshot::Sender<TdsResult<()>>>,
    stall_sleep: Pin<Box<Sleep>>,
    armed_deadline: Option<Instant>,
}

impl SmpDriver {
    pub(crate) fn new(
        stream: Box<dyn Stream>,
        shared: Arc<SmpShared>,
        cmd_rx: mpsc::UnboundedReceiver<SmpDriverCmd>,
    ) -> Self {
        Self {
            stream,
            shared,
            cmd_rx,
            read_state: ReadState::Header {
                buf: [0u8; SMP_HEADER_SIZE],
                filled: 0,
            },
            read_scratch: vec![0u8; SMP_READ_CHUNK_SIZE],
            write_state: WriteState::Idle,
            shutdown_fins: VecDeque::new(),
            pending_shutdown_done: None,
            stall_sleep: Box::pin(tokio::time::sleep(std::time::Duration::from_secs(3600))),
            armed_deadline: None,
        }
    }

    pub(crate) async fn run(mut self) {
        poll_fn(|cx| self.poll_loop(cx)).await;
    }

    fn poll_loop(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let mut need_self_wake = false;

        // 1. Progress outbound writes (up to MAX_FRAMES_PER_POLL).
        match self.poll_writes(cx) {
            LoopStep::Done => return Poll::Ready(()),
            LoopStep::Pending => {}
            LoopStep::BudgetReached => need_self_wake = true,
        }

        // 2. Progress inbound reads (up to MAX_FRAMES_PER_POLL).
        if !matches!(self.write_state, WriteState::ShuttingDown { .. })
            && self.pending_shutdown_done.is_none()
        {
            match self.poll_reads(cx) {
                LoopStep::Done => return Poll::Ready(()),
                LoopStep::Pending => {}
                LoopStep::BudgetReached => need_self_wake = true,
            }
        }

        // 3. Enforce write-stall watchdog when a write or flush is pending with a deadline.
        if let Some(deadline) = self.active_write_deadline() {
            if self.armed_deadline != Some(deadline) {
                self.stall_sleep.as_mut().reset(deadline);
                self.armed_deadline = Some(deadline);
            }
            if self.stall_sleep.as_mut().poll(cx).is_ready() {
                warn!("SMP physical write stalled past deadline; aborting transport");
                self.fail_and_abort(FatalSmpError::Timeout(
                    "SMP physical write stalled past deadline".to_string(),
                ));
                return Poll::Ready(());
            }
        } else {
            self.armed_deadline = None;
        }

        if need_self_wake {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    fn active_write_deadline(&self) -> Option<Instant> {
        match &self.write_state {
            WriteState::Writing { deadline, .. } | WriteState::Flushing { deadline, .. } => {
                *deadline
            }
            WriteState::Idle | WriteState::ShuttingDown { .. } => None,
        }
    }

    fn poll_writes(&mut self, cx: &mut Context<'_>) -> LoopStep {
        let mut frames_completed = 0usize;
        loop {
            match &mut self.write_state {
                WriteState::Idle => {
                    if let Some(fin_bytes) = self.shutdown_fins.pop_front() {
                        self.write_state = WriteState::Writing {
                            buf: fin_bytes.to_vec(),
                            cursor: 0,
                            deadline: None,
                            done_tx: None,
                        };
                        continue;
                    }
                    if let Some(done_tx) = self.pending_shutdown_done.take() {
                        self.write_state = WriteState::ShuttingDown {
                            done_tx: Some(done_tx),
                        };
                        continue;
                    }

                    match self.cmd_rx.poll_recv(cx) {
                        Poll::Ready(Some(cmd)) => {
                            if self.handle_cmd(cmd) {
                                return LoopStep::Done;
                            }
                        }
                        Poll::Ready(None) => {
                            // All multiplexer/session handles dropped: abort stream cleanly.
                            debug!("SMP command channel closed; aborting physical stream");
                            self.fail_and_abort(FatalSmpError::Closed(
                                "SMP connection dropped".to_string(),
                            ));
                            return LoopStep::Done;
                        }
                        Poll::Pending => return LoopStep::Pending,
                    }
                }
                WriteState::Writing {
                    buf,
                    cursor,
                    deadline,
                    done_tx,
                } => {
                    while *cursor < buf.len() {
                        match Pin::new(&mut *self.stream).poll_write(cx, &buf[*cursor..]) {
                            Poll::Ready(Ok(0)) => {
                                let tx = done_tx.take();
                                self.fail_and_abort_with_tx(
                                    FatalSmpError::Closed(
                                        "Physical stream accepted zero bytes during SMP write"
                                            .to_string(),
                                    ),
                                    tx,
                                );
                                return LoopStep::Done;
                            }
                            Poll::Ready(Ok(n)) => {
                                *cursor += n;
                            }
                            Poll::Ready(Err(err)) => {
                                let tx = done_tx.take();
                                self.fail_and_abort_with_tx(
                                    FatalSmpError::Closed(format!("SMP write error: {err}")),
                                    tx,
                                );
                                return LoopStep::Done;
                            }
                            Poll::Pending => return LoopStep::Pending,
                        }
                    }
                    let dl = *deadline;
                    let tx = done_tx.take();
                    self.write_state = WriteState::Flushing {
                        deadline: dl,
                        done_tx: tx,
                    };
                }
                WriteState::Flushing { done_tx, .. } => {
                    match Pin::new(&mut *self.stream).poll_flush(cx) {
                        Poll::Ready(Ok(())) => {
                            if let Some(tx) = done_tx.take() {
                                let _ = tx.send(Ok(()));
                            }
                            self.write_state = WriteState::Idle;
                            frames_completed += 1;
                            if frames_completed >= MAX_FRAMES_PER_POLL {
                                return LoopStep::BudgetReached;
                            }
                        }
                        Poll::Ready(Err(err)) => {
                            let tx = done_tx.take();
                            self.fail_and_abort_with_tx(
                                FatalSmpError::Closed(format!("SMP flush error: {err}")),
                                tx,
                            );
                            return LoopStep::Done;
                        }
                        Poll::Pending => return LoopStep::Pending,
                    }
                }
                WriteState::ShuttingDown { done_tx } => {
                    match Pin::new(&mut *self.stream).poll_shutdown(cx) {
                        Poll::Ready(res) => {
                            self.shared.mark_dead(FatalSmpError::Closed(
                                "SMP connection closed".to_string(),
                            ));
                            if let Some(tx) = done_tx.take() {
                                let _ = tx.send(res.map_err(Error::from));
                            }
                            return LoopStep::Done;
                        }
                        Poll::Pending => return LoopStep::Pending,
                    }
                }
            }
        }
    }

    /// Processes one `SmpDriverCmd`, returning `true` if the driver should exit immediately.
    fn handle_cmd(&mut self, cmd: SmpDriverCmd) -> bool {
        match cmd {
            SmpDriverCmd::Abort => {
                self.fail_and_abort(FatalSmpError::Closed(
                    "SMP transport connection aborted".to_string(),
                ));
                true
            }
            SmpDriverCmd::Shutdown { graceful, done_tx } => {
                if !graceful {
                    self.fail_and_abort_with_tx(
                        FatalSmpError::Closed("SMP connection shut down".to_string()),
                        Some(done_tx),
                    );
                    return true;
                }
                // MC-SMP 3.1.1.2: emit best-effort FINs without blocking for peer FIN
                // because the underlying transport is also closing.
                for entry in self.shared.all_sessions() {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.mark_closing();
                    if let Some((hdr, _)) = core.stamp_fin() {
                        let mut raw = [0u8; SMP_HEADER_SIZE];
                        hdr.encode(&mut raw);
                        self.shutdown_fins.push_back(raw);
                    }
                }
                self.pending_shutdown_done = Some(done_tx);
                false
            }
            SmpDriverCmd::Syn { entry, done_tx } => {
                let hdr = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.stamp_syn()
                };
                trace!(sid = hdr.sid, wndw = hdr.wndw, "SMP TX SYN");
                let mut buf = vec![0u8; SMP_HEADER_SIZE];
                hdr.encode((&mut buf[..SMP_HEADER_SIZE]).try_into().expect("16 bytes"));
                self.write_state = WriteState::Writing {
                    buf,
                    cursor: 0,
                    deadline: None,
                    done_tx: Some(done_tx),
                };
                false
            }
            SmpDriverCmd::Data {
                entry,
                payload,
                deadline,
                mut credit,
                done_tx,
            } => {
                let stamped = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    // Disarm before stamp_data since stamp_data consumes the reservation.
                    credit.disarm();
                    core.stamp_data(payload.len())
                };
                // Local reserved_sends decremented; wake senders waiting on local quota.
                entry.send_window_notify.notify_waiters();

                match stamped {
                    Ok(hdr) => {
                        trace!(
                            sid = hdr.sid,
                            seq = hdr.seqnum,
                            wndw = hdr.wndw,
                            len = payload.len(),
                            "SMP TX DATA"
                        );
                        let mut buf = Vec::with_capacity(SMP_HEADER_SIZE + payload.len());
                        let mut raw_hdr = [0u8; SMP_HEADER_SIZE];
                        hdr.encode(&mut raw_hdr);
                        buf.extend_from_slice(&raw_hdr);
                        buf.extend_from_slice(&payload);
                        self.write_state = WriteState::Writing {
                            buf,
                            cursor: 0,
                            deadline,
                            done_tx: Some(done_tx),
                        };
                    }
                    Err(err) => {
                        let _ = done_tx.send(Err(err));
                    }
                }
                false
            }
            SmpDriverCmd::Ack { entry } => {
                let maybe_hdr = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.stamp_ack_if_needed()
                };
                if let Some(hdr) = maybe_hdr {
                    trace!(
                        sid = hdr.sid,
                        seq = hdr.seqnum,
                        wndw = hdr.wndw,
                        "SMP TX ACK"
                    );
                    let mut buf = vec![0u8; SMP_HEADER_SIZE];
                    hdr.encode((&mut buf[..SMP_HEADER_SIZE]).try_into().expect("16 bytes"));
                    self.write_state = WriteState::Writing {
                        buf,
                        cursor: 0,
                        deadline: None,
                        done_tx: None,
                    };
                }
                false
            }
            SmpDriverCmd::Fin { entry, done_tx } => {
                let stamped = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.stamp_fin()
                };
                match stamped {
                    Some((hdr, recycle_sid)) => {
                        trace!(
                            sid = hdr.sid,
                            seq = hdr.seqnum,
                            wndw = hdr.wndw,
                            recycle_sid,
                            "SMP TX FIN"
                        );
                        if recycle_sid {
                            self.shared.remove_sid(hdr.sid);
                        }
                        let mut buf = vec![0u8; SMP_HEADER_SIZE];
                        hdr.encode((&mut buf[..SMP_HEADER_SIZE]).try_into().expect("16 bytes"));
                        self.write_state = WriteState::Writing {
                            buf,
                            cursor: 0,
                            deadline: None,
                            done_tx: Some(done_tx),
                        };
                    }
                    None => {
                        let _ = done_tx.send(Ok(()));
                    }
                }
                false
            }
        }
    }

    fn poll_reads(&mut self, cx: &mut Context<'_>) -> LoopStep {
        let mut frames_completed = 0usize;
        loop {
            match &mut self.read_state {
                ReadState::Header { buf, filled } => {
                    while *filled < SMP_HEADER_SIZE {
                        let mut read_buf = ReadBuf::new(&mut buf[*filled..]);
                        match Pin::new(&mut *self.stream).poll_read(cx, &mut read_buf) {
                            Poll::Ready(Ok(())) => {
                                let n = read_buf.filled().len();
                                if n == 0 {
                                    self.fail_and_abort(FatalSmpError::Closed(
                                        "Connection closed by server while reading SMP header"
                                            .to_string(),
                                    ));
                                    return LoopStep::Done;
                                }
                                *filled += n;
                            }
                            Poll::Ready(Err(err)) => {
                                self.fail_and_abort(FatalSmpError::Closed(format!(
                                    "SMP read error while reading header: {err}"
                                )));
                                return LoopStep::Done;
                            }
                            Poll::Pending => return LoopStep::Pending,
                        }
                    }

                    let header = match SmpHeader::decode(buf) {
                        Ok(h) => h,
                        Err(err) => {
                            self.fail_and_abort(FatalSmpError::Protocol(err.to_string()));
                            return LoopStep::Done;
                        }
                    };
                    let payload_len = header.payload_len();
                    if payload_len == 0 {
                        *filled = 0;
                        if let Err(err) = self.dispatch_inbound_frame(header, Bytes::new()) {
                            self.fail_and_abort(FatalSmpError::Protocol(err.to_string()));
                            return LoopStep::Done;
                        }
                        frames_completed += 1;
                        if frames_completed >= MAX_FRAMES_PER_POLL {
                            return LoopStep::BudgetReached;
                        }
                    } else {
                        self.read_state = ReadState::Payload {
                            header,
                            payload: BytesMut::with_capacity(payload_len.min(SMP_READ_CHUNK_SIZE)),
                            remaining: payload_len,
                        };
                    }
                }
                ReadState::Payload {
                    header,
                    payload,
                    remaining,
                } => {
                    while *remaining > 0 {
                        let to_read = (*remaining).min(self.read_scratch.len());
                        let mut read_buf = ReadBuf::new(&mut self.read_scratch[..to_read]);
                        match Pin::new(&mut *self.stream).poll_read(cx, &mut read_buf) {
                            Poll::Ready(Ok(())) => {
                                let n = read_buf.filled().len();
                                if n == 0 {
                                    self.fail_and_abort(FatalSmpError::Closed(
                                        "Connection closed by server while reading SMP DATA payload"
                                            .to_string(),
                                    ));
                                    return LoopStep::Done;
                                }
                                payload.extend_from_slice(read_buf.filled());
                                *remaining -= n;
                            }
                            Poll::Ready(Err(err)) if err.kind() == ErrorKind::Interrupted => {
                                continue;
                            }
                            Poll::Ready(Err(err)) => {
                                self.fail_and_abort(FatalSmpError::Closed(format!(
                                    "SMP read error while reading payload: {err}"
                                )));
                                return LoopStep::Done;
                            }
                            Poll::Pending => return LoopStep::Pending,
                        }
                    }

                    let completed_header = *header;
                    let completed_payload = std::mem::take(payload).freeze();
                    self.read_state = ReadState::Header {
                        buf: [0u8; SMP_HEADER_SIZE],
                        filled: 0,
                    };

                    if let Err(err) =
                        self.dispatch_inbound_frame(completed_header, completed_payload)
                    {
                        self.fail_and_abort(FatalSmpError::Protocol(err.to_string()));
                        return LoopStep::Done;
                    }
                    frames_completed += 1;
                    if frames_completed >= MAX_FRAMES_PER_POLL {
                        return LoopStep::BudgetReached;
                    }
                }
            }
        }
    }

    fn dispatch_inbound_frame(&self, header: SmpHeader, payload: Bytes) -> TdsResult<()> {
        trace!(
            sid = header.sid,
            flags = ?header.flags,
            seq = header.seqnum,
            wndw = header.wndw,
            payload_len = payload.len(),
            "SMP RX"
        );

        // MC-SMP 3.3.3.1: client MUST reject SYN from server.
        if header.flags == SmpFlags::Syn {
            return Err(Error::ProtocolError(format!(
                "Client received unexpected SMP SYN for session {} (MC-SMP 3.3.3.1)",
                header.sid
            )));
        }

        // MC-SMP 3.1.5.1: unknown SID for non-SYN is a fatal protocol error.
        let entry = self.shared.get_session(header.sid).ok_or_else(|| {
            Error::ProtocolError(format!(
                "Received SMP {:?} for unknown session {} (MC-SMP 3.1.5.1)",
                header.flags, header.sid
            ))
        })?;

        let outcome = {
            let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
            match header.flags {
                SmpFlags::Data => core.on_recv_data(&header, payload)?,
                SmpFlags::Ack => core.on_recv_ack(&header)?,
                SmpFlags::Fin => core.on_recv_fin(&header)?,
                SmpFlags::Syn => unreachable!("handled above"),
            }
        };

        if outcome.recycle_sid {
            self.shared.remove_sid(header.sid);
        }
        if outcome.wake_senders {
            entry.send_window_notify.notify_waiters();
        }
        if outcome.wake_readers {
            entry.recv_notify.notify_waiters();
        }
        Ok(())
    }

    fn fail_and_abort(&mut self, error: FatalSmpError) {
        let tx = match &mut self.write_state {
            WriteState::Writing { done_tx, .. }
            | WriteState::Flushing { done_tx, .. }
            | WriteState::ShuttingDown { done_tx } => done_tx.take(),
            WriteState::Idle => None,
        };
        self.fail_and_abort_with_tx(error, tx);
    }

    fn fail_and_abort_with_tx(
        &mut self,
        error: FatalSmpError,
        active_tx: Option<oneshot::Sender<TdsResult<()>>>,
    ) {
        self.stream.abort();
        let tds_err = error.to_tds_error();
        self.shared.mark_dead(error);
        if let Some(tx) = active_tx {
            let _ = tx.send(Err(tds_err));
        }
        if let Some(tx) = self.pending_shutdown_done.take() {
            let _ = tx.send(Err(self.shared.dead_error()));
        }
        // Drain any remaining queued commands so their SendCreditGuards and waiters
        // fail cleanly immediately rather than lingering until receiver drop.
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                SmpDriverCmd::Syn { done_tx, .. }
                | SmpDriverCmd::Data { done_tx, .. }
                | SmpDriverCmd::Fin { done_tx, .. }
                | SmpDriverCmd::Shutdown { done_tx, .. } => {
                    let _ = done_tx.send(Err(self.shared.dead_error()));
                }
                SmpDriverCmd::Ack { .. } | SmpDriverCmd::Abort => {}
            }
        }
    }
}

enum LoopStep {
    Done,
    Pending,
    BudgetReached,
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};

    use super::*;
    use crate::connection::transport::smp::header::{INITIAL_SMP_WINDOW, MAX_SMP_FRAME_LENGTH};
    use crate::connection::transport::smp::multiplexer::SmpMultiplexer;
    use crate::connection::transport::smp::session::MAX_LOCAL_INFLIGHT_SENDS_PER_SID;
    use crate::core::CancelHandle;

    async fn read_smp_frame(stream: &mut DuplexStream) -> (SmpHeader, Vec<u8>) {
        let mut raw_hdr = [0u8; SMP_HEADER_SIZE];
        stream.read_exact(&mut raw_hdr).await.expect("read SMP hdr");
        let hdr = SmpHeader::decode(&raw_hdr).expect("valid SMP hdr");
        let mut payload = vec![0u8; hdr.payload_len()];
        if !payload.is_empty() {
            stream
                .read_exact(&mut payload)
                .await
                .expect("read SMP payload");
        }
        (hdr, payload)
    }

    async fn write_smp_frame(stream: &mut DuplexStream, hdr: SmpHeader, payload: &[u8]) {
        let mut raw_hdr = [0u8; SMP_HEADER_SIZE];
        hdr.encode(&mut raw_hdr);
        stream.write_all(&raw_hdr).await.expect("write SMP hdr");
        if !payload.is_empty() {
            stream.write_all(payload).await.expect("write SMP payload");
        }
        stream.flush().await.expect("flush SMP frame");
    }

    #[tokio::test]
    async fn delayed_ack_sent_every_two_consumed_packets() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let session = mux.open_session().expect("open sid 0");

        let (syn, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(syn, SmpHeader::syn(0, 4));

        // Server sends 4 DATA packets filling initial window (seq 1..=4).
        for seq in 1..=4u32 {
            let payload = format!("pkt-{seq}");
            write_smp_frame(
                &mut server_io,
                SmpHeader::data(0, payload.len(), seq, 4).unwrap(),
                payload.as_bytes(),
            )
            .await;
        }

        // Wait until all 4 are buffered in recv_queue; NO ACK should be sent before consumption.
        tokio::time::timeout(Duration::from_secs(2), async {
            while session.recv_queue_len() < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("4 packets buffered");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), read_smp_frame(&mut server_io))
                .await
                .is_err(),
            "driver must not eagerly ACK before higher layer consumes"
        );

        // Consume packet 1: diff = 1 (< 2), no ACK yet.
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt-1"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), read_smp_frame(&mut server_io))
                .await
                .is_err(),
            "delayed ACK should wait for 2nd consumed packet"
        );

        // Consume packet 2: diff = 2 -> ACK(seq=0, wndw=6) emitted (MC-SMP Appendix A <3>).
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt-2"
        );
        let (ack1, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(ack1, SmpHeader::ack(0, 0, 6));

        // Consume packets 3 & 4 -> ACK(seq=0, wndw=8).
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt-3"
        );
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt-4"
        );
        let (ack2, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(ack2, SmpHeader::ack(0, 0, 8));
    }

    #[tokio::test]
    async fn data_piggybacks_wndw_and_elides_redundant_ack() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let session = mux.open_session().expect("open sid 0");
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Receive 1 packet and consume it (high_water_for_recv = 5, no standalone ACK).
        write_smp_frame(&mut server_io, SmpHeader::data(0, 2, 1, 4).unwrap(), b"hi").await;
        assert_eq!(session.recv_data().await.unwrap().unwrap().as_ref(), b"hi");

        // Sending DATA piggybacks WNDW = 5 (updating last_high_water_for_recv = 5).
        session.send_data(b"req", None, None).await.unwrap();
        let (data_hdr, data_body) = read_smp_frame(&mut server_io).await;
        assert_eq!(data_hdr, SmpHeader::data(0, 3, 1, 5).unwrap());
        assert_eq!(data_body, b"req");

        // Next consumed packet brings high_water_for_recv to 6 (diff from 5 is 1 -> no ACK).
        write_smp_frame(&mut server_io, SmpHeader::data(0, 2, 2, 4).unwrap(), b"ok").await;
        assert_eq!(session.recv_data().await.unwrap().unwrap().as_ref(), b"ok");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), read_smp_frame(&mut server_io))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn paused_session_does_not_starve_sibling() {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        assert_eq!(s0.sid(), 0);
        assert_eq!(s1.sid(), 1);
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1

        // Fill s0's receive window (4 packets) and pause reading s0.
        for seq in 1..=4u32 {
            write_smp_frame(
                &mut server_io,
                SmpHeader::data(0, 4, seq, 4).unwrap(),
                b"hold",
            )
            .await;
        }

        // Meanwhile exchange 10 packets on s1 unimpeded (well past s1's initial window of 4).
        let server_task = tokio::spawn(async move {
            let mut s1_wndw = INITIAL_SMP_WINDOW;
            for seq in 1..=10u32 {
                while seq > s1_wndw {
                    let (ack, _) = read_smp_frame(&mut server_io).await;
                    assert_eq!(ack.flags, SmpFlags::Ack);
                    assert_eq!(ack.sid, 1);
                    s1_wndw = ack.wndw;
                }
                let msg = format!("s1-{seq:02}");
                write_smp_frame(
                    &mut server_io,
                    SmpHeader::data(1, msg.len(), seq, 4).unwrap(),
                    msg.as_bytes(),
                )
                .await;
            }
            server_io
        });

        for seq in 1..=10u32 {
            let got = s1.recv_data().await.unwrap().unwrap();
            assert_eq!(got.as_ref(), format!("s1-{seq:02}").as_bytes());
        }
        let _server_io = server_task.await.unwrap();

        // Now resume s0 and verify all 4 held packets arrive intact.
        for _ in 0..4 {
            assert_eq!(s0.recv_data().await.unwrap().unwrap().as_ref(), b"hold");
        }
    }

    #[tokio::test]
    async fn send_blocks_at_window_and_wakes_on_ack_and_cancel_writes_zero_bytes() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let session = Arc::new(mux.open_session().unwrap());
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Send 4 DATA packets to exhaust initial send window (4).
        for i in 1..=4u32 {
            session.send_data(&[i as u8; 8], None, None).await.unwrap();
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!(hdr.seqnum, i);
            assert_eq!(body, vec![i as u8; 8]);
        }

        // 5th send with CancelHandle blocks on window; cancel writes 0 bytes & leaks 0 credit.
        let cancel = CancelHandle::new();
        let cancel_clone = cancel.child_handle();
        let s_clone = Arc::clone(&session);
        let cancelled_send = tokio::spawn(async move {
            s_clone
                .send_data(b"cancelled", None, Some(&cancel_clone))
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        assert!(matches!(
            cancelled_send.await.unwrap(),
            Err(Error::OperationCancelledError(_))
        ));

        // 5th send without cancel blocks until server sends ACK(seq=0, wndw=6).
        let s_clone2 = Arc::clone(&session);
        let blocked_send =
            tokio::spawn(async move { s_clone2.send_data(b"fifth", None, None).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked_send.is_finished());

        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await;
        blocked_send
            .await
            .unwrap()
            .expect("5th send succeeds after ACK");

        let (hdr5, body5) = read_smp_frame(&mut server_io).await;
        assert_eq!(hdr5.seqnum, 5);
        assert_eq!(body5, b"fifth");
    }

    #[tokio::test]
    async fn zero_byte_data_and_coalesced_over_32k_and_split_payloads() {
        let (client_io, mut server_io) = tokio::io::duplex(512 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // 0-byte DATA packet (LENGTH=16) followed by real DATA packet must NOT report EOF.
        write_smp_frame(&mut server_io, SmpHeader::data(0, 0, 1, 4).unwrap(), &[]).await;
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 5, 2, 4).unwrap(),
            b"after",
        )
        .await;
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"after"
        );

        // Coalesced DATA frame > 32,768 bytes (e.g. 64 KiB) streams in bounded chunks cleanly.
        let big = vec![0xABu8; 64 * 1024];
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, big.len(), 3, 4).unwrap(),
            &big,
        )
        .await;
        let got = session.recv_data().await.unwrap().unwrap();
        assert_eq!(got.len(), big.len());
        assert!(got.iter().all(|&b| b == 0xAB));
        assert!(big.len() + SMP_HEADER_SIZE <= MAX_SMP_FRAME_LENGTH);
    }

    #[tokio::test]
    async fn fin_never_overtakes_committed_data_and_sid_not_reused_before_peer_fin() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let s0 = mux.open_session().unwrap();
        assert_eq!(s0.sid(), 0);
        let _ = read_smp_frame(&mut server_io).await; // SYN 0

        s0.send_data(b"one", None, None).await.unwrap();
        s0.close().await.unwrap();
        drop(s0);

        let (f1, p1) = read_smp_frame(&mut server_io).await;
        let (f2, p2) = read_smp_frame(&mut server_io).await;
        assert_eq!(f1, SmpHeader::data(0, 3, 1, 4).unwrap());
        assert_eq!(p1, b"one");
        assert_eq!(f2, SmpHeader::fin(0, 1, 4));
        assert!(p2.is_empty());

        // Before server sends FIN for SID 0, SID 0 stays in table (FinSent) -> not recycled!
        assert_eq!(mux.active_sid_count(), 1);

        // Server replies FIN for SID 0 -> SID 0 transitions to Closed and is removed.
        write_smp_frame(&mut server_io, SmpHeader::fin(0, 0, 4), &[]).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while mux.active_sid_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("SID 0 recycled after peer FIN");
    }

    #[tokio::test]
    async fn client_rejects_server_syn_and_unknown_sid() {
        // Case 1: Server sends SYN (MC-SMP 3.3.3.1)
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let s0 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await;
        write_smp_frame(&mut server_io, SmpHeader::syn(9, 4), &[]).await;
        assert!(matches!(s0.recv_data().await, Err(Error::ProtocolError(_))));
        assert!(mux.is_dead());

        // Case 2: Server sends DATA for unknown SID (MC-SMP 3.1.5.1)
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let s0 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await;
        write_smp_frame(&mut server_io, SmpHeader::data(42, 1, 1, 4).unwrap(), b"x").await;
        assert!(matches!(s0.recv_data().await, Err(Error::ProtocolError(_))));
        assert!(mux.is_dead());
    }

    #[tokio::test]
    async fn transport_eof_fires_failure_hook_and_wakes_all_sessions() {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let hook_fired = Arc::new(AtomicUsize::new(0));
        let hook_clone = Arc::clone(&hook_fired);
        mux.set_on_physical_failure(move || {
            hook_clone.fetch_add(1, Ordering::SeqCst);
        });

        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        drop(server_io);

        assert!(matches!(
            s0.recv_data().await,
            Err(Error::ConnectionClosed(_))
        ));
        assert!(matches!(
            s1.recv_data().await,
            Err(Error::ConnectionClosed(_))
        ));
        assert!(mux.is_dead());
        assert_eq!(hook_fired.load(Ordering::SeqCst), 1);
    }

    /// Custom Stream simulating Windows `SchannelTlsStream`: returns partial writes
    /// and `Poll::Pending` mid-frame, and PANICS/FAILS if `poll_flush` is ever called
    /// between a pending `poll_write` and its completion retry.
    struct StrictSchannelMockStream {
        inner: DuplexStream,
        max_chunk: usize,
        pending_every: usize,
        write_calls: usize,
        write_in_progress: bool,
        flush_during_pending_write: Arc<AtomicBool>,
    }

    impl AsyncRead for StrictSchannelMockStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for StrictSchannelMockStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.write_calls += 1;
            if self.write_calls % self.pending_every == 1 {
                self.write_in_progress = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.write_in_progress = false;
            let len = buf.len().min(self.max_chunk);
            Pin::new(&mut self.inner).poll_write(cx, &buf[..len])
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.write_in_progress {
                self.flush_during_pending_write
                    .store(true, Ordering::SeqCst);
                return Poll::Ready(Err(io::Error::other(
                    "poll_flush called during pending poll_write (SchannelTlsStream hazard)",
                )));
            }
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for StrictSchannelMockStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
    }

    #[tokio::test]
    async fn never_flushes_during_pending_write() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let violation = Arc::new(AtomicBool::new(false));
        let mock = StrictSchannelMockStream {
            inner: client_io,
            max_chunk: 7, // force multiple partial writes across header + payload
            pending_every: 2,
            write_calls: 0,
            write_in_progress: false,
            flush_during_pending_write: Arc::clone(&violation),
        };
        let mux = SmpMultiplexer::start(Box::new(mock));
        let s = mux.open_session().unwrap();
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
        s.send_data(payload, None, None).await.unwrap();

        let (syn, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(syn, SmpHeader::syn(0, 4));
        let (data_hdr, data_body) = read_smp_frame(&mut server_io).await;
        assert_eq!(data_hdr, SmpHeader::data(0, payload.len(), 1, 4).unwrap());
        assert_eq!(data_body, payload);
        assert!(!violation.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn wedged_write_aborts_on_deadline() {
        struct WedgeAfterSyn {
            syn_written: usize,
            aborted: Arc<AtomicBool>,
        }
        impl AsyncRead for WedgeAfterSyn {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Pending
            }
        }
        impl AsyncWrite for WedgeAfterSyn {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.syn_written < SMP_HEADER_SIZE {
                    let take = (SMP_HEADER_SIZE - self.syn_written).min(buf.len());
                    self.syn_written += take;
                    Poll::Ready(Ok(take))
                } else {
                    Poll::Pending
                }
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        impl Stream for WedgeAfterSyn {
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn abort(&mut self) {
                self.aborted.store(true, Ordering::SeqCst);
            }
        }

        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(Box::new(WedgeAfterSyn {
            syn_written: 0,
            aborted: Arc::clone(&aborted),
        }));
        let s = mux.open_session().unwrap();
        let deadline = Instant::now() + Duration::from_millis(50);
        let res = s.send_data(b"wedged", Some(deadline), None).await;
        assert!(matches!(res, Err(Error::TimeoutError(_))));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !aborted.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("wedged physical stream must be aborted on deadline");
        assert!(mux.is_dead());
    }

    #[tokio::test]
    async fn local_send_quota_bounds_large_peer_wndw() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Peer advertises WNDW = 100.
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 100), &[]).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Verify local send quota prevents > MAX_LOCAL_INFLIGHT_SENDS_PER_SID queued at once
        // while still allowing sequential sends up to 20 packets.
        assert_eq!(MAX_LOCAL_INFLIGHT_SENDS_PER_SID, 4);
        let reader_task = tokio::spawn(async move {
            for seq in 1..=20u32 {
                let (hdr, body) = read_smp_frame(&mut server_io).await;
                assert_eq!(hdr.seqnum, seq);
                assert_eq!(body, vec![seq as u8; 4]);
            }
        });
        for seq in 1..=20u32 {
            s.send_data(&[seq as u8; 4], None, None).await.unwrap();
        }
        reader_task.await.unwrap();
    }

    #[tokio::test]
    async fn current_thread_read_write_fairness() {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let s = Arc::new(mux.open_session().unwrap());
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Echo server that simultaneously feeds inbound packets and reads outbound packets,
        // keeping window open to stress MAX_FRAMES_PER_POLL fairness on current_thread runtime.
        let server = tokio::spawn(async move {
            let mut rx_seq = 0u32;
            let mut tx_seq = 0u32;
            let mut peer_wndw = INITIAL_SMP_WINDOW;
            let mut pending_echo: VecDeque<Vec<u8>> = VecDeque::new();

            while tx_seq < 24 {
                while pending_echo.is_empty() || tx_seq >= peer_wndw {
                    let (h, b) = read_smp_frame(&mut server_io).await;
                    peer_wndw = h.wndw;
                    if h.flags == SmpFlags::Data {
                        rx_seq += 1;
                        assert_eq!(h.seqnum, rx_seq);
                        pending_echo.push_back(b);
                        if rx_seq.is_multiple_of(2) {
                            write_smp_frame(
                                &mut server_io,
                                SmpHeader::ack(0, tx_seq, rx_seq + INITIAL_SMP_WINDOW),
                                &[],
                            )
                            .await;
                        }
                    } else {
                        assert_eq!(h.flags, SmpFlags::Ack);
                    }
                }
                while tx_seq < peer_wndw {
                    let Some(body) = pending_echo.pop_front() else {
                        break;
                    };
                    tx_seq += 1;
                    write_smp_frame(
                        &mut server_io,
                        SmpHeader::data(0, body.len(), tx_seq, rx_seq + INITIAL_SMP_WINDOW)
                            .unwrap(),
                        &body,
                    )
                    .await;
                }
            }
        });

        let s_tx = Arc::clone(&s);
        let sender = tokio::spawn(async move {
            for i in 1..=24u32 {
                s_tx.send_data(&i.to_le_bytes(), None, None).await.unwrap();
            }
        });

        for i in 1..=24u32 {
            let got = s.recv_data().await.unwrap().unwrap();
            assert_eq!(got.as_ref(), &i.to_le_bytes());
        }
        sender.await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_closes_all_sessions_and_try_recv_data_skips_empty() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        assert_eq!(
            s0.state(),
            crate::connection::transport::smp::SmpSessionState::Established
        );
        assert!(!s0.is_dead());
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1

        // Queue empty DATA then real DATA and verify non-blocking try_recv_data skips empty.
        write_smp_frame(&mut server_io, SmpHeader::data(0, 0, 1, 4).unwrap(), &[]).await;
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 2, 4).unwrap(),
            b"fast",
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while s0.recv_queue_len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(s0.try_recv_data().unwrap().unwrap().as_ref(), b"fast");
        assert!(s0.try_recv_data().unwrap().is_none());

        // Graceful shutdown emits FINs for open sessions and marks multiplexer dead.
        let mux_clone = Arc::clone(&mux);
        let shutdown_task = tokio::spawn(async move { mux_clone.shutdown(true).await });
        let (f1, _) = read_smp_frame(&mut server_io).await;
        let (f2, _) = read_smp_frame(&mut server_io).await;
        // Consume any delayed ACK before FINs if emitted
        let mut fins = Vec::new();
        for f in [f1, f2] {
            if f.flags == SmpFlags::Fin {
                fins.push(f.sid);
            }
        }
        while fins.len() < 2 {
            let (f, _) = read_smp_frame(&mut server_io).await;
            if f.flags == SmpFlags::Fin {
                fins.push(f.sid);
            }
        }
        fins.sort_unstable();
        assert_eq!(fins, vec![0, 1]);
        shutdown_task.await.unwrap().unwrap();
        assert!(mux.is_dead());
        assert!(s1.is_dead());
    }

    #[tokio::test]
    async fn abort_and_enqueue_failure_rolls_back_without_deadlock() {
        let (client_io, _server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io));
        let _ = mux.runtime_handle();
        let s = mux.open_session().unwrap();
        mux.abort();
        // Yield so driver exits and drops cmd_rx, forcing cmd_tx.send failure path.
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            s.send_data(b"after-abort", None, None).await,
            Err(Error::ConnectionClosed(_))
        ));
    }
}
