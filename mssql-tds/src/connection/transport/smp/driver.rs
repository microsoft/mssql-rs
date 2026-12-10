// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Full-duplex `[MC-SMP]` I/O driver (`SmpDriver`).
//!
//! Holds the stream in an [`SmpReadCell`], which session readers and writers
//! borrow under a try-lock, and progresses inbound reads and outbound writes in
//! one `poll_fn` loop with:
//! - Strict 3-state write machine (`Idle -> Writing -> Flushing`) so `poll_flush`
//!   never interrupts a pending `poll_write` (required by `SchannelTlsStream`),
//! - Bounded per-poll work budget (`MAX_FRAMES_PER_POLL`) for `current_thread` fairness,
//! - Coalesced writes on plaintext streams: frames already queued behind the first
//!   share its write and flush (`MAX_COALESCED_BYTES`); over TLS each frame is
//!   written alone,
//! - Buffered inbound reads (`SMP_READ_CHUNK_SIZE`) that decode and validate each
//!   header in place before reserving room for its payload,
//! - Write-stall watchdog aborting wedged physical streams past active deadlines,
//! - Demand-driven reads while a response streams: session readers read the stream
//!   themselves ([`read_inline`]), keeping their own payloads in the read buffer,
//!   and the task reads only for waiting readers, so on Windows SQL Server's sends
//!   do not each wake a parked thread,
//! - Inline writes: a request's `EOM` packet and the first packets of a message,
//!   and a reader's `ACK`, are written on the sender's thread when nothing else
//!   writes ([`write_inline`]).

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::ErrorKind;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::task::{Context, Poll, Waker, ready};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio::io::ReadBuf;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, Sleep};
use tracing::{debug, trace, warn};

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::header::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
use crate::connection::transport::smp::multiplexer::{
    FatalSmpError, SendCreditGuard, SmpSessionEntry, SmpShared,
};
use crate::connection::transport::smp::session::MAX_LOCAL_INFLIGHT_SENDS_PER_SID;
use crate::core::TdsResult;
use crate::error::Error;

/// Maximum frames processed per direction per `poll_fn` tick before self-waking.
const MAX_FRAMES_PER_POLL: usize = 8;

/// Queued frames gathered into one write and one flush; a batch exceeds it by at
/// most the last frame added.
const MAX_COALESCED_BYTES: usize = 64 * 1024;

/// Free space requested from the stream per inbound read, so one read (or one
/// TLS record drain) yields several frames instead of a header and a payload read
/// per frame. A frame larger than this is read whole once its header validates.
const SMP_READ_CHUNK_SIZE: usize = 64 * 1024;

/// Frames a session reader may dispatch from the stream, and empty `DATA`
/// payloads it may skip in its queue, per poll before it yields: bounds how long
/// it holds the stream for other sessions' frames, and its own thread.
pub(crate) const MAX_INLINE_FRAMES: usize = MAX_FRAMES_PER_POLL;

/// The physical stream and its unread bytes, shared by the driver task and the
/// session readers that read it inline while a response streams ([`read_inline`]).
///
/// Only the driver task holds it strongly: when the task ends, however it ends,
/// the stream is closed once any reader still holding it lets go. Nobody holds it
/// across `Pending`. The task never blocks on it: it only tries the lock, and a
/// reader that releases it wakes the task if the task found it busy meanwhile, so
/// an application thread descheduled while holding it cannot stall the runtime.
pub(crate) struct SmpReadCell {
    io: Mutex<SmpIo>,
    /// The driver task found the cell busy and waits for its holder to release it.
    task_wanted: AtomicBool,
}

pub(crate) struct SmpIo {
    stream: Box<dyn Stream>,
    /// Inbound bytes read from the stream but not yet dispatched as frames.
    rx: BytesMut,
    /// Addresses of the part of `rx`'s allocation that a read has initialized,
    /// passed to the next read as initialized ([`poll_read_rx`]) until a
    /// reservation that may allocate ([`reserve_rx`]).
    rx_initialized: Option<Range<usize>>,
    /// A failure a session reader or writer found, for the driver task to publish.
    fatal: Option<FatalSmpError>,
    /// The transport failed or is shutting down: nobody reads the stream again.
    stopped: bool,
    /// The outbound write in progress, shared with senders writing inline
    /// ([`write_inline`]), which start one only from `Idle`.
    write: WriteState,
    /// Completions of the frames in the current `Writing`/`Flushing` batch.
    batch_done: Vec<oneshot::Sender<TdsResult<()>>>,
    /// Reused for multi-frame batches, header-only frames and inline writes.
    coalesce_buf: Vec<u8>,
}

fn try_lock_io(io: &Mutex<SmpIo>) -> Option<MutexGuard<'_, SmpIo>> {
    match io.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl SmpReadCell {
    fn new(stream: Box<dyn Stream>) -> Self {
        Self {
            io: Mutex::new(SmpIo {
                stream,
                rx: BytesMut::with_capacity(SMP_READ_CHUNK_SIZE),
                rx_initialized: None,
                fatal: None,
                stopped: false,
                write: WriteState::Idle,
                batch_done: Vec::new(),
                coalesce_buf: Vec::new(),
            }),
            task_wanted: AtomicBool::new(false),
        }
    }

    /// The driver task's acquisition. On contention it asks the holder to wake the
    /// task and returns `None`. Its want stays set until it acquires the cell,
    /// and session readers and writers leave the cell to it meanwhile
    /// ([`lock_for_inline`]), so they cannot starve it of the stream.
    fn lock_for_driver(&self) -> Option<MutexGuard<'_, SmpIo>> {
        if let Some(io) = try_lock_io(&self.io) {
            self.task_wanted.store(false, Ordering::Relaxed);
            return Some(io);
        }
        self.task_wanted.store(true, Ordering::Relaxed);
        // Pairs with the fence in `ReleaseNotice::drop`: either this retry sees the
        // holder's unlock, or the holder sees `task_wanted` and wakes the task.
        fence(Ordering::SeqCst);
        let io = try_lock_io(&self.io)?;
        self.task_wanted.store(false, Ordering::Relaxed);
        Some(io)
    }

    /// Where the next inbound byte is or will be read to, for tests of how the
    /// read buffer is reused.
    #[cfg(test)]
    pub(crate) fn unread_at(&self) -> *const u8 {
        self.io
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rx
            .as_ptr()
    }
}

/// A session reader's or writer's acquisition: none while the driver task wants
/// the cell.
fn lock_for_inline(cell: &SmpReadCell) -> Option<MutexGuard<'_, SmpIo>> {
    if cell.task_wanted.load(Ordering::Relaxed) {
        return None;
    }
    try_lock_io(&cell.io)
}

/// Wakes the driver task if it found the cell busy, once the holder released it.
struct ReleaseNotice<'a> {
    cell: &'a SmpReadCell,
    shared: &'a SmpShared,
}

impl Drop for ReleaseNotice<'_> {
    fn drop(&mut self) {
        fence(Ordering::SeqCst);
        if self.cell.task_wanted.load(Ordering::Relaxed) {
            self.shared.wake_driver();
        }
    }
}

/// The cell as held by a session reader. Fields drop in declaration order, so the
/// lock is released before the driver task is told.
struct InlineIo<'a> {
    io: MutexGuard<'a, SmpIo>,
    _notice: ReleaseNotice<'a>,
}

/// How a session reader's own read of the stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineRead {
    /// A `DATA` payload or `FIN` for the reader's session was dispatched.
    OwnData,
    /// The stream has nothing more for now; the driver task is registered for it,
    /// and everything that arrived before the read was dispatched.
    WouldBlock,
    /// Another reader or the driver task holds the stream, or the task wants it.
    Busy,
    /// The transport failed, ended, or is shutting down; the driver task publishes
    /// the failure.
    Stopped,
    /// The reader used up its read budget, or the task its cooperative budget;
    /// what remains unread is unknown.
    Budget,
}

/// Reads the stream and dispatches its frames (`MC-SMP 3.1.5`) on a session
/// reader's thread, until a `DATA` payload or `FIN` for session `own` arrives, the
/// stream would block, or `budget` frames are dispatched.
///
/// Frames already buffered are dispatched before the stream is polled, and with
/// the frames read alongside the reader's own; those left over when the budget
/// runs out are left to the driver task, which is woken for them and dispatches
/// buffered frames whether or not anyone waits. The stream is polled with
/// `driver`, the driver task's waker: when it would block, the task, which
/// outlives the caller's future, is the one registered for more. A failure is kept
/// for the task to publish, and the task is woken for it.
pub(crate) fn read_inline(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    driver: &Waker,
    own: Option<u16>,
    budget: &mut usize,
) -> InlineRead {
    let Some(cell) = cell.upgrade() else {
        return InlineRead::Stopped;
    };
    let Some(io) = lock_for_inline(&cell) else {
        return InlineRead::Busy;
    };
    let mut held = InlineIo {
        io,
        _notice: ReleaseNotice {
            cell: &cell,
            shared,
        },
    };
    let outcome = read_held(&mut held.io, shared, driver, own, budget);
    let backlog = matches!(
        next_buffered_frame(&held.io.rx),
        Ok(BufferedFrame::Complete(_))
    );
    drop(held);
    if backlog || outcome == InlineRead::Stopped {
        shared.wake_driver();
    }
    outcome
}

fn read_held(
    io: &mut SmpIo,
    shared: &SmpShared,
    driver: &Waker,
    own: Option<u16>,
    budget: &mut usize,
) -> InlineRead {
    if io.stopped || io.fatal.is_some() || shared.is_dead() {
        return InlineRead::Stopped;
    }
    let epoch = shared.catch_up_epoch();
    let mut cx = Context::from_waker(driver);
    let mut own_ready = false;
    loop {
        let needed = loop {
            match next_buffered_frame(&io.rx) {
                Ok(BufferedFrame::Complete(header)) => {
                    if *budget == 0 {
                        return if own_ready {
                            InlineRead::OwnData
                        } else {
                            InlineRead::Budget
                        };
                    }
                    *budget -= 1;
                    let frame_len = SMP_HEADER_SIZE + header.payload_len();
                    // A DATA payload for this reader's own session is split off `rx`
                    // instead of copied into the session's arena: the reader takes
                    // every queued payload, and drops each once copied out, before it
                    // reads the stream again, so `rx` is normally free for reuse by
                    // then. Until the last payload cut from it is dropped, `rx`'s whole
                    // allocation (64 KiB, more after a larger frame) stays pinned, and
                    // the next read allocates afresh. Other sessions' payloads, which
                    // may wait longer, get the arena.
                    let dispatched = if own == Some(header.sid)
                        && header.flags == SmpFlags::Data
                        && header.payload_len() > 0
                    {
                        io.rx.advance(SMP_HEADER_SIZE);
                        let payload = io.rx.split_to(header.payload_len()).freeze();
                        dispatch_frame(shared, header, FramePayload::Taken(payload), own)
                    } else {
                        let payload = FramePayload::Buffered(&io.rx[SMP_HEADER_SIZE..frame_len]);
                        let dispatched = dispatch_frame(shared, header, payload, own);
                        io.rx.advance(frame_len);
                        dispatched
                    };
                    match dispatched {
                        Ok(for_own) => own_ready |= for_own,
                        Err(err) => {
                            io.fatal = Some(FatalSmpError::protocol(err));
                            return InlineRead::Stopped;
                        }
                    }
                }
                Ok(BufferedFrame::Incomplete { needed }) => break needed,
                Err(err) => {
                    io.fatal = Some(FatalSmpError::protocol(err));
                    return InlineRead::Stopped;
                }
            }
        };
        if own_ready {
            return InlineRead::OwnData;
        }
        if *budget == 0 {
            return InlineRead::Budget;
        }
        reserve_rx(io, needed);
        match poll_read_rx(io, &mut cx) {
            Poll::Ready(Ok(0)) => {
                io.fatal = Some(closed_while_reading(&io.rx));
                return InlineRead::Stopped;
            }
            Poll::Ready(Ok(_)) => {}
            Poll::Ready(Err(err)) if err.kind() == ErrorKind::Interrupted => {}
            Poll::Ready(Err(err)) => {
                io.fatal = Some(FatalSmpError::io("SMP read failed", err));
                return InlineRead::Stopped;
            }
            Poll::Pending => {
                return if read_would_block(shared, epoch) {
                    InlineRead::WouldBlock
                } else {
                    InlineRead::Budget
                };
            }
        }
    }
}

/// Whether a stream read that returned `Pending` found nothing to read. Out of
/// cooperative budget, tokio returns `Pending` without polling the stream, which
/// proves nothing about what arrived. A pass that started at catch-up `epoch` and
/// found the stream empty has dispatched everything that arrived before it.
fn read_would_block(shared: &SmpShared, epoch: u64) -> bool {
    let found_empty = tokio::task::coop::has_budget_remaining();
    if found_empty {
        shared.note_caught_up(epoch);
    }
    found_empty
}

/// Makes room in `rx` for the next read: `needed` bytes and at least
/// `SMP_READ_CHUNK_SIZE`. Room found in its allocation keeps what earlier reads
/// initialized there ([`poll_read_rx`]); a reservation that may allocate forgets
/// it first, since a reallocation may return memory spanning the old addresses
/// without their contents.
fn reserve_rx(io: &mut SmpIo, needed: usize) {
    let additional = needed.max(SMP_READ_CHUNK_SIZE);
    if !io.rx.try_reclaim(additional) {
        io.rx_initialized = None;
        io.rx.reserve(additional);
    }
}

/// Reads from the stream into `rx`'s spare capacity, as
/// `tokio_util::io::poll_read_buf` does, but passes the part of it that an
/// earlier read already initialized as initialized. `tokio-native-tls` (Linux,
/// and macOS outside Strict encryption) reads through OpenSSL's or Secure
/// Transport's `&mut [u8]` API, so it zeroes every byte of the buffer it is not
/// told is initialized (`ReadBuf::initialize_unfilled`) before each read: each
/// read would otherwise zero `SMP_READ_CHUNK_SIZE` bytes that the previous read
/// had zeroed, which a connection without MARS, reading into an initialized
/// buffer, never does.
fn poll_read_rx(io: &mut SmpIo, cx: &mut Context<'_>) -> Poll<std::io::Result<usize>> {
    let spare = io.rx.spare_capacity_mut();
    let range = spare.as_ptr_range();
    let region = range.start as usize..range.end as usize;
    let mut buf = ReadBuf::uninit(spare);
    match &io.rx_initialized {
        Some(known) if known.start <= region.start && region.end <= known.end => {
            // SAFETY: a read initialized every byte of `known` in the allocation
            // `rx` still has: `reserve_rx` forgets `known` before any reservation
            // that may allocate, and the ones that keep it (`try_reclaim`) stay in
            // the allocation and copy only initialized bytes within it. Initialized
            // bytes stay initialized, and `region` lies inside `known`.
            unsafe { buf.assume_init(region.len()) };
        }
        _ => io.rx_initialized = None,
    }
    let filled = buf.filled().as_ptr();
    let polled = Pin::new(&mut *io.stream).poll_read(cx, &mut buf);
    assert_eq!(
        filled,
        buf.filled().as_ptr(),
        "the stream replaced the read buffer"
    );
    // A TLS stream initializes the whole buffer even when the read would block.
    if io.rx_initialized.is_none() && buf.initialized().len() == region.len() {
        io.rx_initialized = Some(region);
    }
    let read = buf.filled().len();
    ready!(polled)?;
    // SAFETY: the stream filled the first `read` bytes of the spare capacity.
    unsafe { io.rx.advance_mut(read) };
    Poll::Ready(Ok(read))
}

/// How a sender's own write of a `DATA` frame went ([`write_inline`]).
pub(crate) enum InlineWrite {
    /// Written and flushed on the sender's thread.
    Written,
    /// Committed, its write, flush or failure left to the driver task, which
    /// reports through the receiver.
    HandedOver(oneshot::Receiver<TdsResult<()>>),
    /// Not written: queue it.
    NotNow,
}

/// Writes one `DATA` frame of `entry` on the sender's thread, as a connection
/// without MARS does, instead of handing it to the driver task. The transport
/// asks for it for a request's `EOM` packet and the first packets of a message;
/// a long message's later packets gain by leaving the write to the task while
/// the sender prepares the next. Only from an idle writer with nothing queued for
/// the task,
/// while the task does not want the stream, and when nothing of the session is
/// queued before it, so its frames reach the wire in the order sent: a queued
/// `DATA` holds a send reservation until the task stamps it, a queued `FIN`
/// marks the session closing, and its `SYN` is stamped first. `SYN`s, whose
/// order SQL Server checks (spec-ambiguities.md, MC-SMP 3.3.2.2), are never
/// written here.
///
/// The header is stamped at wire-commit time under the session's lock, so
/// `SEQNUM` and `WNDW` follow wire order (`MC-SMP 3.1.5.2.1`). A write or flush
/// that would block is left to the task as a write it started itself, and a
/// failure is left for it to publish; the sender waits for either through the
/// task, which is woken for it.
pub(crate) fn write_inline(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    driver: &Waker,
    entry: &SmpSessionEntry,
    payload: &[u8],
    deadline: Option<Instant>,
) -> InlineWrite {
    let Some(cell) = cell.upgrade() else {
        return InlineWrite::NotNow;
    };
    let Some(io) = lock_for_inline(&cell) else {
        return InlineWrite::NotNow;
    };
    let mut held = InlineIo {
        io,
        _notice: ReleaseNotice {
            cell: &cell,
            shared,
        },
    };
    let io = &mut *held.io;
    if !writer_idle(io, shared) {
        return InlineWrite::NotNow;
    }
    let header = {
        let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
        if !core.syn_stamped || core.reserved_sends != 0 || !core.try_reserve_send() {
            return InlineWrite::NotNow;
        }
        match core.stamp_data(payload.len()) {
            Ok(header) => header,
            Err(_) => return InlineWrite::NotNow,
        }
    };
    trace!(
        sid = header.sid,
        seq = header.seqnum,
        wndw = header.wndw,
        len = payload.len(),
        "SMP TX DATA inline"
    );
    let mut buf = take_coalesce_buf(&mut io.coalesce_buf);
    let mut raw = [0u8; SMP_HEADER_SIZE];
    header.encode(&mut raw);
    buf.extend_from_slice(&raw);
    buf.extend_from_slice(payload);
    let outcome = match write_frame_held(io, driver, buf, deadline) {
        FrameWrite::Written => InlineWrite::Written,
        FrameWrite::HandedOver | FrameWrite::Failed => InlineWrite::HandedOver(write_waiter(io)),
    };
    drop(held);
    if !matches!(outcome, InlineWrite::Written) {
        shared.wake_driver();
    }
    outcome
}

/// Writes `entry`'s `ACK` (`MC-SMP 3.1.5.2.3`) on the reader's thread on the
/// terms of [`write_inline`], sparing the driver task a turn that would hold
/// the stream while the reader reads it. `false` when it must be queued
/// instead. It is stamped at wire-commit time, and elided if a `DATA` of the
/// session advertised the window meanwhile.
pub(crate) fn write_ack_inline(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    driver: &Waker,
    entry: &SmpSessionEntry,
) -> bool {
    let Some(cell) = cell.upgrade() else {
        return false;
    };
    let Some(io) = lock_for_inline(&cell) else {
        return false;
    };
    let mut held = InlineIo {
        io,
        _notice: ReleaseNotice {
            cell: &cell,
            shared,
        },
    };
    let io = &mut *held.io;
    if !writer_idle(io, shared) {
        return false;
    }
    let stamped = {
        let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
        core.stamp_ack_if_needed()
    };
    let Some(header) = stamped else {
        return true;
    };
    trace!(
        sid = header.sid,
        seq = header.seqnum,
        wndw = header.wndw,
        "SMP TX ACK inline"
    );
    let mut buf = take_coalesce_buf(&mut io.coalesce_buf);
    let mut raw = [0u8; SMP_HEADER_SIZE];
    header.encode(&mut raw);
    buf.extend_from_slice(&raw);
    let written = matches!(write_frame_held(io, driver, buf, None), FrameWrite::Written);
    drop(held);
    if !written {
        shared.wake_driver();
    }
    true
}

/// Nothing is being written, and nothing waits for the driver task to write it,
/// which an inline frame would overtake, possibly again and again.
fn writer_idle(io: &SmpIo, shared: &SmpShared) -> bool {
    !io.stopped
        && io.fatal.is_none()
        && !shared.is_dead()
        && matches!(io.write, WriteState::Idle)
        && !shared.has_queued_cmds()
}

enum FrameWrite {
    Written,
    HandedOver,
    Failed,
}

/// Writes one whole frame from an idle writer, with the driver task's waker.
/// What would block is left to the task as a write it started itself
/// (`SchannelTlsStream` must be offered the same bytes again, and is never
/// flushed mid-write); a failure is kept for the task to publish.
fn write_frame_held(
    io: &mut SmpIo,
    driver: &Waker,
    buf: Vec<u8>,
    deadline: Option<Instant>,
) -> FrameWrite {
    let mut cx = Context::from_waker(driver);
    let mut cursor = 0;
    while cursor < buf.len() {
        let failure = match Pin::new(&mut *io.stream).poll_write(&mut cx, &buf[cursor..]) {
            Poll::Ready(Ok(0)) => FatalSmpError::Closed(
                "Physical stream accepted zero bytes during SMP write".to_string(),
            ),
            Poll::Ready(Ok(n)) => {
                cursor += n;
                continue;
            }
            Poll::Ready(Err(err)) => FatalSmpError::io("SMP write failed", err),
            Poll::Pending => {
                io.write = WriteState::Writing {
                    buf,
                    cursor,
                    deadline,
                    reusable: true,
                };
                return FrameWrite::HandedOver;
            }
        };
        io.fatal.get_or_insert(failure);
        return FrameWrite::Failed;
    }
    io.coalesce_buf = buf;
    match Pin::new(&mut *io.stream).poll_flush(&mut cx) {
        Poll::Ready(Ok(())) => FrameWrite::Written,
        Poll::Ready(Err(err)) => {
            io.fatal
                .get_or_insert(FatalSmpError::io("SMP flush failed", err));
            FrameWrite::Failed
        }
        Poll::Pending => {
            io.write = WriteState::Flushing { deadline };
            FrameWrite::HandedOver
        }
    }
}

/// A waiter for the write in progress, completed by the driver task with it, or
/// failed as the task publishes why it ended.
fn write_waiter(io: &mut SmpIo) -> oneshot::Receiver<TdsResult<()>> {
    let (tx, rx) = oneshot::channel();
    io.batch_done.push(tx);
    rx
}

/// The failure for an end of stream with `rx` holding what was read of a frame.
fn closed_while_reading(rx: &BytesMut) -> FatalSmpError {
    let section = if rx.len() < SMP_HEADER_SIZE {
        "header"
    } else {
        "DATA payload"
    };
    FatalSmpError::Closed(format!(
        "Connection closed by server while reading SMP {section}"
    ))
}

/// Decodes and validates the header at the front of `rx` (`MC-SMP 2.2.1`),
/// reporting whether its whole frame is buffered or how many more bytes it needs.
fn next_buffered_frame(rx: &BytesMut) -> TdsResult<BufferedFrame> {
    let Some(raw) = rx.first_chunk::<SMP_HEADER_SIZE>() else {
        return Ok(BufferedFrame::Incomplete {
            needed: SMP_HEADER_SIZE - rx.len(),
        });
    };
    let header = SmpHeader::decode(raw)?;
    let total = header.length as usize;
    Ok(match total.checked_sub(rx.len()) {
        Some(missing) if missing > 0 => BufferedFrame::Incomplete { needed: missing },
        _ => BufferedFrame::Complete(header),
    })
}

/// The bytes of an inbound frame's payload.
enum FramePayload<'a> {
    /// Still in the read buffer.
    Buffered(&'a [u8]),
    /// A `DATA` payload split off the read buffer by its session's own reader.
    Taken(Bytes),
}

impl FramePayload<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Buffered(bytes) => bytes.len(),
            Self::Taken(bytes) => bytes.len(),
        }
    }
}

/// Hands one inbound frame to its session. Returns whether it was a `DATA`
/// payload or `FIN` for session `reader`, the inline reader dispatching it, whose
/// waker is then not woken: that reader is running.
fn dispatch_frame(
    shared: &SmpShared,
    header: SmpHeader,
    payload: FramePayload<'_>,
    reader: Option<u16>,
) -> TdsResult<bool> {
    trace!(
        sid = header.sid,
        flags = ?header.flags,
        seq = header.seqnum,
        wndw = header.wndw,
        payload_len = payload.len(),
        "SMP RX"
    );

    // A SYN on a known session breaks MC-SMP 3.1.5.1's MUST, and a client SHOULD
    // reject any SYN (3.3.3.1).
    if header.flags == SmpFlags::Syn {
        return Err(Error::ProtocolError(format!(
            "Client received unexpected SMP SYN for session {} (MC-SMP 3.3.3.1)",
            header.sid
        )));
    }

    // MC-SMP 3.1.5.1: unknown SID for non-SYN is a fatal protocol error.
    let entry = shared.get_session(header.sid).ok_or_else(|| {
        Error::ProtocolError(format!(
            "Received SMP {:?} for unknown session {} (MC-SMP 3.1.5.1)",
            header.flags, header.sid
        ))
    })?;

    let outcome = {
        let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
        let outcome = match header.flags {
            SmpFlags::Data => match payload {
                FramePayload::Buffered(bytes) => core.on_recv_data(&header, bytes)?,
                FramePayload::Taken(bytes) => core.on_recv_taken_data(&header, bytes)?,
            },
            SmpFlags::Ack => core.on_recv_ack(&header)?,
            SmpFlags::Fin => core.on_recv_fin(&header)?,
            SmpFlags::Syn => unreachable!("handled above"),
        };
        // Its reader's wait is over once something is queued for it, so the
        // driver task stops reading for it before it even runs.
        if outcome.wake_readers && core.end_reader_wait() {
            shared.remove_read_waiter();
        }
        outcome
    };

    if outcome.recycle_sid {
        shared.remove_sid(header.sid);
    }
    if outcome.wake_senders {
        entry.send_window_notify.notify_waiters();
    }
    let for_reader = outcome.wake_readers && reader == Some(header.sid);
    if outcome.wake_readers && !for_reader {
        entry.recv_waker.wake();
    }
    Ok(for_reader)
}

pub(crate) enum SmpDriverCmd {
    Syn {
        entry: Arc<SmpSessionEntry>,
    },
    Data {
        entry: Arc<SmpSessionEntry>,
        /// The whole frame: an `SMP_HEADER_SIZE` slot the driver stamps at
        /// wire-commit time, followed by the payload.
        frame: Vec<u8>,
        deadline: Option<Instant>,
        credit: SendCreditGuard,
        /// `None` when the sender does not wait for the write.
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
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
}

enum WriteState {
    Idle,
    /// Calling `poll_write` ONLY until `cursor == buf.len()`. Never calls
    /// `poll_flush` in this state (`SchannelTlsStream` duplicate-plaintext invariant)
    /// and never changes `buf`, which the stream may have partially encrypted.
    /// Completions of the frames in `buf` wait in `SmpDriver::batch_done`.
    Writing {
        buf: Vec<u8>,
        cursor: usize,
        deadline: Option<Instant>,
        /// `buf` is the driver's coalescing buffer, kept for reuse once written;
        /// otherwise a sender's `DATA` frame, handed back for a later one.
        reusable: bool,
    },
    /// All bytes accepted by `poll_write`; now flushing transport buffers.
    Flushing {
        deadline: Option<Instant>,
    },
    /// Graceful shutdown: all best-effort FINs flushed, calling `poll_shutdown`.
    ShuttingDown {
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
}

/// One outbound frame stamped at wire-commit time.
struct OutFrame {
    bytes: FrameBytes,
    done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    deadline: Option<Instant>,
}

impl OutFrame {
    fn header(hdr: SmpHeader, done_tx: Option<oneshot::Sender<TdsResult<()>>>) -> Self {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        hdr.encode(&mut raw);
        Self {
            bytes: FrameBytes::Header(raw),
            done_tx,
            deadline: None,
        }
    }
}

enum FrameBytes {
    /// A `DATA` frame built by its sender, header stamped in place.
    Data(Vec<u8>),
    /// A header-only `SYN`, `ACK` or `FIN` frame.
    Header([u8; SMP_HEADER_SIZE]),
}

impl FrameBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Data(frame) => frame,
            Self::Header(raw) => raw,
        }
    }
}

enum CmdOutcome {
    Frame(OutFrame),
    /// Handled without a frame: an elided `ACK`, a failed stamp, or graceful shutdown.
    Handled,
    /// The driver must exit.
    Exit,
}

/// How the driver task ends, published once it released the stream.
enum Terminal {
    Failed {
        error: FatalSmpError,
        /// The waiter of the command being executed, given the failure itself.
        active_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
    ShutDown {
        result: std::io::Result<()>,
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
}

pub(crate) struct SmpDriver {
    /// Held strongly only here, so the stream closes when the task ends.
    cell: Arc<SmpReadCell>,
    shared: Arc<SmpShared>,
    cmd_rx: mpsc::UnboundedReceiver<SmpDriverCmd>,
    /// Off where SQL Server reads each write on its own, a TLS record or a
    /// named-pipe message: it must hold whole SMP frames of at most one packet in
    /// total (spec-ambiguities.md, MC-SMP 2.1).
    coalesce_writes: bool,
    /// Best-effort FIN frames queued during graceful shutdown before `poll_shutdown`.
    shutdown_fins: VecDeque<[u8; SMP_HEADER_SIZE]>,
    pending_shutdown_done: Option<oneshot::Sender<TdsResult<()>>>,
    stall_sleep: Pin<Box<Sleep>>,
    armed_deadline: Option<Instant>,
    terminal: Option<Terminal>,
    /// The write waiters left in the cell when the task ended, failed as it
    /// publishes why.
    orphaned_done: Vec<oneshot::Sender<TdsResult<()>>>,
    /// How the task ended was published; see `Drop`.
    published: bool,
}

impl SmpDriver {
    pub(crate) fn new(
        stream: Box<dyn Stream>,
        shared: Arc<SmpShared>,
        cmd_rx: mpsc::UnboundedReceiver<SmpDriverCmd>,
    ) -> Self {
        Self {
            coalesce_writes: !stream.delimits_writes(),
            cell: Arc::new(SmpReadCell::new(stream)),
            shared,
            cmd_rx,
            shutdown_fins: VecDeque::new(),
            pending_shutdown_done: None,
            stall_sleep: Box::pin(tokio::time::sleep(std::time::Duration::from_secs(3600))),
            armed_deadline: None,
            terminal: None,
            orphaned_done: Vec::new(),
            published: false,
        }
    }

    /// The stream, for session readers; it lives only as long as this task.
    pub(crate) fn read_cell(&self) -> Weak<SmpReadCell> {
        Arc::downgrade(&self.cell)
    }

    pub(crate) async fn run(mut self) {
        poll_fn(|cx| self.poll_loop(cx)).await;
    }

    fn poll_loop(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        // Registers this task's waker before anything else, so every later wake
        // (an abort, a reader, the stream) reaches this poll or the next.
        let abort = self.shared.poll_abort_requested(cx);
        let cell = Arc::clone(&self.cell);
        let Some(mut io) = cell.lock_for_driver() else {
            // Its holder wakes this task once it lets go.
            return Poll::Pending;
        };
        let need_self_wake = self.poll_io(cx, &mut io, abort);
        if let Some(terminal) = &mut self.terminal {
            io.stopped = true;
            if let Terminal::Failed { active_tx, .. } = terminal {
                // A graceful shutdown under way when the task failed hears why.
                if active_tx.is_none()
                    && let WriteState::ShuttingDown { done_tx } = &mut io.write
                {
                    *active_tx = done_tx.take();
                }
                io.stream.abort();
            }
            self.orphaned_done.append(&mut io.batch_done);
        }
        drop(io);
        // Published with the stream released: the failure hook it runs may drop
        // sessions, which must not wait on a lock their own readers take.
        if let Some(terminal) = self.terminal.take() {
            self.publish(terminal);
            return Poll::Ready(());
        }
        if need_self_wake {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    /// One turn with the stream held. Returns whether to poll again at once; a
    /// turn that ends the task records why in `terminal`.
    fn poll_io(&mut self, cx: &mut Context<'_>, io: &mut SmpIo, abort: bool) -> bool {
        // Checked before any I/O: an abort must preempt a write the stream holds
        // pending, which a queued command would never reach. A retirement turns
        // the error into `Retired` where it is published.
        if abort {
            self.fail_and_abort(FatalSmpError::Closed(
                "SMP transport connection aborted".to_string(),
            ));
            return false;
        }
        if let Some(error) = io.fatal.take() {
            self.fail_and_abort(error);
            return false;
        }
        let mut need_self_wake = false;

        // 1. Progress outbound writes (up to MAX_FRAMES_PER_POLL).
        match self.poll_writes(cx, io) {
            LoopStep::Done => return false,
            LoopStep::Pending => {}
            LoopStep::BudgetReached => need_self_wake = true,
        }

        // 2. Progress inbound reads (up to MAX_FRAMES_PER_POLL). Nobody reads
        // once a graceful shutdown started.
        if matches!(io.write, WriteState::ShuttingDown { .. })
            || self.pending_shutdown_done.is_some()
        {
            io.stopped = true;
        } else {
            match self.poll_reads(cx, io) {
                LoopStep::Done => return false,
                LoopStep::Pending => {}
                LoopStep::BudgetReached => need_self_wake = true,
            }
        }

        // 3. Enforce write-stall watchdog when a write or flush is pending with a deadline.
        if let Some(deadline) = active_write_deadline(&io.write) {
            if self.armed_deadline != Some(deadline) {
                self.stall_sleep.as_mut().reset(deadline);
                self.armed_deadline = Some(deadline);
            }
            if self.stall_sleep.as_mut().poll(cx).is_ready() {
                warn!("SMP physical write stalled past deadline; aborting transport");
                // A connection failure to every other session: only the frame
                // whose deadline passed reports a timeout, from its own wait.
                self.fail_and_abort(FatalSmpError::Closed(
                    "SMP physical write stalled past its deadline; the connection was aborted"
                        .to_string(),
                ));
                return false;
            }
        } else {
            self.armed_deadline = None;
        }
        need_self_wake
    }

    fn poll_writes(&mut self, cx: &mut Context<'_>, io: &mut SmpIo) -> LoopStep {
        // Every command taken from `cmd_rx` counts, including those that write
        // nothing, so a long queue cannot starve reads or the stall watchdog.
        let mut dequeued = 0usize;
        loop {
            match &mut io.write {
                WriteState::Idle => {
                    if !self.shutdown_fins.is_empty() {
                        let mut buf = take_coalesce_buf(&mut io.coalesce_buf);
                        let count = if self.coalesce_writes {
                            self.shutdown_fins.len()
                        } else {
                            1
                        };
                        for raw in self.shutdown_fins.drain(..count) {
                            buf.extend_from_slice(&raw);
                        }
                        io.write = WriteState::Writing {
                            buf,
                            cursor: 0,
                            deadline: None,
                            reusable: true,
                        };
                        continue;
                    }
                    if let Some(done_tx) = self.pending_shutdown_done.take() {
                        io.write = WriteState::ShuttingDown {
                            done_tx: Some(done_tx),
                        };
                        continue;
                    }
                    if dequeued >= MAX_FRAMES_PER_POLL {
                        return LoopStep::BudgetReached;
                    }

                    match self.cmd_rx.poll_recv(cx) {
                        Poll::Ready(Some(cmd)) => {
                            dequeued += 1;
                            match self.stamp_cmd(cmd) {
                                CmdOutcome::Frame(frame) => {
                                    if self.start_batch(io, frame, &mut dequeued) {
                                        return LoopStep::Done;
                                    }
                                }
                                CmdOutcome::Handled => {}
                                CmdOutcome::Exit => return LoopStep::Done,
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
                    reusable,
                } => {
                    while *cursor < buf.len() {
                        match Pin::new(&mut *io.stream).poll_write(cx, &buf[*cursor..]) {
                            Poll::Ready(Ok(0)) => {
                                self.fail_and_abort(FatalSmpError::Closed(
                                    "Physical stream accepted zero bytes during SMP write"
                                        .to_string(),
                                ));
                                return LoopStep::Done;
                            }
                            Poll::Ready(Ok(n)) => {
                                *cursor += n;
                            }
                            Poll::Ready(Err(err)) => {
                                self.fail_and_abort(FatalSmpError::io("SMP write failed", err));
                                return LoopStep::Done;
                            }
                            Poll::Pending => return LoopStep::Pending,
                        }
                    }
                    let (written, reusable, deadline) = (std::mem::take(buf), *reusable, *deadline);
                    if reusable {
                        io.coalesce_buf = written;
                    } else {
                        self.shared.recycle_frame(written);
                    }
                    io.write = WriteState::Flushing { deadline };
                }
                WriteState::Flushing { .. } => match Pin::new(&mut *io.stream).poll_flush(cx) {
                    Poll::Ready(Ok(())) => {
                        for tx in io.batch_done.drain(..) {
                            let _ = tx.send(Ok(()));
                        }
                        io.write = WriteState::Idle;
                    }
                    Poll::Ready(Err(err)) => {
                        self.fail_and_abort(FatalSmpError::io("SMP flush failed", err));
                        return LoopStep::Done;
                    }
                    Poll::Pending => return LoopStep::Pending,
                },
                WriteState::ShuttingDown { done_tx } => {
                    match Pin::new(&mut *io.stream).poll_shutdown(cx) {
                        Poll::Ready(result) => {
                            self.terminal = Some(Terminal::ShutDown {
                                result,
                                done_tx: done_tx.take(),
                            });
                            return LoopStep::Done;
                        }
                        Poll::Pending => return LoopStep::Pending,
                    }
                }
            }
        }
    }

    /// Starts writing `first` together with the frames already queued behind it,
    /// within `MAX_COALESCED_BYTES` and the per-poll command budget, so they share
    /// one write sequence and one flush. Where SQL Server reads each write on its
    /// own (TLS, named pipes) every frame is written alone. Returns `true` if the
    /// driver must exit.
    fn start_batch(&mut self, io: &mut SmpIo, first: OutFrame, dequeued: &mut usize) -> bool {
        let mut deadline = first.deadline;
        io.batch_done.extend(first.done_tx);
        // A lone DATA frame is written from its sender's buffer without a copy.
        let (mut buf, mut reusable) = match first.bytes {
            FrameBytes::Data(frame) => (frame, false),
            FrameBytes::Header(raw) => {
                let mut buf = take_coalesce_buf(&mut io.coalesce_buf);
                buf.extend_from_slice(&raw);
                (buf, true)
            }
        };
        while self.coalesce_writes
            && *dequeued < MAX_FRAMES_PER_POLL
            && buf.len() < MAX_COALESCED_BYTES
        {
            let Ok(cmd) = self.cmd_rx.try_recv() else {
                break;
            };
            *dequeued += 1;
            // A shutdown's FINs and stream shutdown follow the frames before it.
            let ends_batch = matches!(cmd, SmpDriverCmd::Shutdown { .. });
            match self.stamp_cmd(cmd) {
                CmdOutcome::Frame(next) => {
                    if !reusable {
                        let mut joined = take_coalesce_buf(&mut io.coalesce_buf);
                        joined.extend_from_slice(&buf);
                        self.shared
                            .recycle_frame(std::mem::replace(&mut buf, joined));
                        reusable = true;
                    }
                    buf.extend_from_slice(next.bytes.as_slice());
                    if let FrameBytes::Data(frame) = next.bytes {
                        self.shared.recycle_frame(frame);
                    }
                    io.batch_done.extend(next.done_tx);
                    deadline = earliest(deadline, next.deadline);
                }
                CmdOutcome::Handled => {}
                CmdOutcome::Exit => return true,
            }
            if ends_batch {
                break;
            }
        }
        io.write = WriteState::Writing {
            buf,
            cursor: 0,
            deadline,
            reusable,
        };
        false
    }

    /// Stamps one command's frame at wire-commit time (`MC-SMP 3.1.5.2.1`), so
    /// `SEQNUM`/`WNDW` follow queue order.
    fn stamp_cmd(&mut self, cmd: SmpDriverCmd) -> CmdOutcome {
        self.shared.cmd_taken();
        match cmd {
            SmpDriverCmd::Shutdown { graceful, done_tx } => {
                if !graceful {
                    self.fail_and_abort_with_tx(
                        FatalSmpError::Closed("SMP connection shut down".to_string()),
                        Some(done_tx),
                    );
                    return CmdOutcome::Exit;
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
                CmdOutcome::Handled
            }
            SmpDriverCmd::Syn { entry } => {
                let hdr = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.stamp_syn()
                };
                trace!(sid = hdr.sid, wndw = hdr.wndw, "SMP TX SYN");
                CmdOutcome::Frame(OutFrame::header(hdr, None))
            }
            SmpDriverCmd::Data {
                entry,
                mut frame,
                deadline,
                mut credit,
                done_tx,
            } => {
                let payload_len = frame.len() - SMP_HEADER_SIZE;
                let (stamped, frees_quota) = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    // Stamping keeps `seq_num_for_send + reserved_sends` constant, so the
                    // only sender it can unblock is one waiting on a full local quota.
                    let frees_quota = core.reserved_sends >= MAX_LOCAL_INFLIGHT_SENDS_PER_SID;
                    // Disarm before stamp_data since stamp_data consumes the reservation.
                    credit.disarm();
                    (core.stamp_data(payload_len), frees_quota)
                };
                if frees_quota {
                    entry.send_window_notify.notify_waiters();
                }

                match stamped {
                    Ok(hdr) => {
                        trace!(
                            sid = hdr.sid,
                            seq = hdr.seqnum,
                            wndw = hdr.wndw,
                            len = payload_len,
                            "SMP TX DATA"
                        );
                        let header_slot: &mut [u8; SMP_HEADER_SIZE] = (&mut frame
                            [..SMP_HEADER_SIZE])
                            .try_into()
                            .expect("frame starts with a header slot");
                        hdr.encode(header_slot);
                        CmdOutcome::Frame(OutFrame {
                            bytes: FrameBytes::Data(frame),
                            done_tx,
                            deadline,
                        })
                    }
                    Err(err) => {
                        if let Some(tx) = done_tx {
                            let _ = tx.send(Err(err));
                        }
                        CmdOutcome::Handled
                    }
                }
            }
            SmpDriverCmd::Ack { entry } => {
                let maybe_hdr = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.stamp_ack_if_needed()
                };
                match maybe_hdr {
                    Some(hdr) => {
                        trace!(
                            sid = hdr.sid,
                            seq = hdr.seqnum,
                            wndw = hdr.wndw,
                            "SMP TX ACK"
                        );
                        CmdOutcome::Frame(OutFrame::header(hdr, None))
                    }
                    None => CmdOutcome::Handled,
                }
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
                        CmdOutcome::Frame(OutFrame::header(hdr, Some(done_tx)))
                    }
                    None => {
                        let _ = done_tx.send(Ok(()));
                        CmdOutcome::Handled
                    }
                }
            }
        }
    }

    fn poll_reads(&mut self, cx: &mut Context<'_>, io: &mut SmpIo) -> LoopStep {
        let epoch = self.shared.catch_up_epoch();
        let mut frames_completed = 0usize;
        loop {
            // Dispatch every complete buffered frame before reading again, so a
            // later EOF or read error never preempts frames that fully arrived.
            let needed = match next_buffered_frame(&io.rx) {
                Ok(BufferedFrame::Complete(header)) => {
                    let frame_len = SMP_HEADER_SIZE + header.payload_len();
                    // The session copies a valid DATA payload out of `rx` into its own
                    // arena, so no other session's bytes are pinned by it.
                    let dispatched = dispatch_frame(
                        &self.shared,
                        header,
                        FramePayload::Buffered(&io.rx[SMP_HEADER_SIZE..frame_len]),
                        None,
                    );
                    io.rx.advance(frame_len);
                    if let Err(err) = dispatched {
                        self.fail_and_abort(FatalSmpError::protocol(err));
                        return LoopStep::Done;
                    }
                    frames_completed += 1;
                    if frames_completed >= MAX_FRAMES_PER_POLL {
                        return LoopStep::BudgetReached;
                    }
                    continue;
                }
                Ok(BufferedFrame::Incomplete { needed }) => needed,
                Err(err) => {
                    self.fail_and_abort(FatalSmpError::protocol(err));
                    return LoopStep::Done;
                }
            };
            if !self.should_read(&io.write) {
                // Leaves the stream unpolled; on Windows its next data then wakes
                // no thread.
                return LoopStep::Pending;
            }

            // `needed` is bounded by MAX_SMP_FRAME_LENGTH once a header validated.
            reserve_rx(io, needed);
            match poll_read_rx(io, cx) {
                Poll::Ready(Ok(0)) => {
                    self.fail_and_abort(closed_while_reading(&io.rx));
                    return LoopStep::Done;
                }
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(err)) if err.kind() == ErrorKind::Interrupted => {}
                Poll::Ready(Err(err)) => {
                    self.fail_and_abort(FatalSmpError::io("SMP read failed", err));
                    return LoopStep::Done;
                }
                Poll::Pending => {
                    // Out of cooperative budget, tokio has already woken this task.
                    read_would_block(&self.shared, epoch);
                    return LoopStep::Pending;
                }
            }
        }
    }

    /// Whether the task polls the stream for more. Always, unless a response
    /// streams on the connection ([`SmpShared::demand_mode`]): then only while a
    /// reader or a sender waiting for credit needs a frame, or a write is stalled
    /// (the peer may be waiting for its sends to drain before it reads ours). On
    /// Windows a socket poll that finds nothing re-arms its AFD poll, and each
    /// send of the response would then wake this task for one packet.
    fn should_read(&self, write: &WriteState) -> bool {
        !self.shared.demand_mode()
            || self.shared.has_read_waiters()
            || matches!(
                write,
                WriteState::Writing { .. } | WriteState::Flushing { .. }
            )
    }

    /// Records that the task ends with `error`. The stream is aborted with the
    /// cell still held, and the failure published once it is released.
    fn fail_and_abort(&mut self, error: FatalSmpError) {
        self.fail_and_abort_with_tx(error, None);
    }

    fn fail_and_abort_with_tx(
        &mut self,
        error: FatalSmpError,
        active_tx: Option<oneshot::Sender<TdsResult<()>>>,
    ) {
        if self.terminal.is_none() {
            self.terminal = Some(Terminal::Failed { error, active_tx });
        }
    }

    /// Publishes how the task ended: marks the connection dead, which runs the
    /// failure hook and wakes every session, and fails whatever still waits on
    /// the task.
    fn publish(&mut self, terminal: Terminal) {
        self.published = true;
        let (error, active_tx) = match terminal {
            Terminal::ShutDown { result, done_tx } => {
                self.shared
                    .mark_dead(FatalSmpError::Closed("SMP connection closed".to_string()));
                for tx in self.orphaned_done.drain(..) {
                    let _ = tx.send(Err(self.shared.dead_error()));
                }
                if let Some(tx) = done_tx {
                    let _ = tx.send(result.map_err(Error::from));
                }
                return;
            }
            Terminal::Failed { error, active_tx } => (error, active_tx),
        };
        let tds_err = error.to_tds_error();
        self.shared.mark_dead(error);
        if let Some(tx) = active_tx {
            let _ = tx.send(Err(tds_err));
        }
        for tx in self.orphaned_done.drain(..) {
            let _ = tx.send(Err(self.shared.dead_error()));
        }
        if let Some(tx) = self.pending_shutdown_done.take() {
            let _ = tx.send(Err(self.shared.dead_error()));
        }
        // Drain any remaining queued commands so their SendCreditGuards and waiters
        // fail cleanly immediately rather than lingering until receiver drop.
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.shared.cmd_taken();
            match cmd {
                SmpDriverCmd::Data {
                    done_tx: Some(done_tx),
                    ..
                }
                | SmpDriverCmd::Fin { done_tx, .. }
                | SmpDriverCmd::Shutdown { done_tx, .. } => {
                    let _ = done_tx.send(Err(self.shared.dead_error()));
                }
                SmpDriverCmd::Data { done_tx: None, .. }
                | SmpDriverCmd::Syn { .. }
                | SmpDriverCmd::Ack { .. } => {}
            }
        }
    }
}

/// A task dropped before it ended (its runtime shut down) never published why:
/// without this, sessions waiting on it, and session readers relying on it to
/// read for them, would wait forever. Write and shutdown waiters left in the
/// cell are failed with it; if a session holds the cell this instant, they fail
/// as it lets go and the cell, which only this task holds for longer, is dropped.
impl Drop for SmpDriver {
    fn drop(&mut self) {
        if !self.published {
            if let Some(mut io) = try_lock_io(&self.cell.io) {
                self.orphaned_done.append(&mut io.batch_done);
                if let WriteState::ShuttingDown { done_tx } = &mut io.write {
                    self.orphaned_done.extend(done_tx.take());
                }
            }
            let terminal = self.terminal.take().unwrap_or(Terminal::Failed {
                error: FatalSmpError::Closed("SMP driver task stopped".to_string()),
                active_tx: None,
            });
            self.publish(terminal);
        }
    }
}

/// The deadline of the write or flush in progress, which the stall watchdog
/// enforces.
fn active_write_deadline(write: &WriteState) -> Option<Instant> {
    match write {
        WriteState::Writing { deadline, .. } | WriteState::Flushing { deadline, .. } => *deadline,
        WriteState::Idle | WriteState::ShuttingDown { .. } => None,
    }
}

fn take_coalesce_buf(coalesce_buf: &mut Vec<u8>) -> Vec<u8> {
    let mut buf = std::mem::take(coalesce_buf);
    buf.clear();
    buf
}
/// The earlier of two optional deadlines, where `None` sets no deadline.
fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

enum LoopStep {
    Done,
    Pending,
    BudgetReached,
}

/// Progress of the frame at the front of the driver's inbound buffer.
enum BufferedFrame {
    /// Header validated and the whole frame (header + payload) is buffered.
    Complete(SmpHeader),
    /// More bytes are required before the frame can be dispatched.
    Incomplete { needed: usize },
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use futures::FutureExt;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

    use super::*;
    use crate::connection::transport::smp::header::{INITIAL_SMP_WINDOW, MAX_SMP_FRAME_LENGTH};
    use crate::connection::transport::smp::multiplexer::{SmpMultiplexer, SmpSession};
    use crate::connection::transport::smp::session::{
        MAX_LOCAL_INFLIGHT_SENDS_PER_SID, SmpRecvGrowthPool, SmpRecvWindow, SmpSessionState,
    };
    use crate::core::CancelHandle;
    use crate::error::TimeoutErrorType;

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
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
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
    async fn wide_receive_window_streams_without_acks_and_acks_every_quarter() {
        let (client_io, mut server_io) = tokio::io::duplex(1024 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), 64);
        let session = mux.open_session().expect("open sid 0");
        let (syn, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(syn, SmpHeader::syn(0, 64));

        // The peer spends all 64 credits before hearing anything back.
        for seq in 1..=64u32 {
            write_smp_frame(
                &mut server_io,
                SmpHeader::data(0, 4, seq, 4).unwrap(),
                &seq.to_le_bytes(),
            )
            .await;
        }
        for seq in 1..=64u32 {
            assert_eq!(
                session.recv_data().await.unwrap().unwrap().as_ref(),
                &seq.to_le_bytes()
            );
        }
        // ACKs are stamped when the driver dequeues them, so ACKs queued while the
        // reader raced ahead coalesce into fewer frames carrying the latest window.
        let mut windows = Vec::new();
        while let Ok((ack, _)) =
            tokio::time::timeout(Duration::from_millis(50), read_smp_frame(&mut server_io)).await
        {
            assert_eq!((ack.flags, ack.sid, ack.seqnum), (SmpFlags::Ack, 0, 0));
            windows.push(ack.wndw);
        }
        assert!(
            (1..=4).contains(&windows.len()),
            "at most one ACK per quarter window: {windows:?}"
        );
        assert!(windows.windows(2).all(|w| w[0] < w[1]), "{windows:?}");
        // All 64 retrieved: at most threshold - 1 = 15 packets of credit stay unadvertised.
        assert!((113..=128).contains(windows.last().unwrap()), "{windows:?}");
    }

    const GROWING: SmpRecvWindow = SmpRecvWindow {
        base: 64,
        max: 1024,
    };

    /// Writes DATA frames `seqs` on SID 0, each with `len` payload bytes.
    async fn write_data_frames(
        server_io: &mut DuplexStream,
        seqs: std::ops::RangeInclusive<u32>,
        len: usize,
    ) {
        let payload = vec![7u8; len];
        for seq in seqs {
            write_smp_frame(
                server_io,
                SmpHeader::data(0, len, seq, 4).unwrap(),
                &payload,
            )
            .await;
        }
    }

    /// Reads the client's ACKs until none arrives for 50 ms and returns their WNDW.
    async fn drain_acks(server_io: &mut DuplexStream) -> Vec<u32> {
        let mut windows = Vec::new();
        while let Ok((ack, _)) =
            tokio::time::timeout(Duration::from_millis(50), read_smp_frame(server_io)).await
        {
            assert_eq!(ack.flags, SmpFlags::Ack);
            windows.push(ack.wndw);
        }
        windows
    }

    /// A reader that retrieves a whole base window at once grows it: the next ACK
    /// advertises three more windows, and the peer may spend all of them.
    #[tokio::test(start_paused = true)]
    async fn fast_reader_advertises_a_grown_window() {
        let (client_io, mut server_io) = tokio::io::duplex(4 * 1024 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), GROWING);
        let session = mux.open_session().expect("open sid 0");
        assert_eq!(
            read_smp_frame(&mut server_io).await.0,
            SmpHeader::syn(0, 64)
        );

        write_data_frames(&mut server_io, 1..=64, 8000).await;
        for _ in 0..64 {
            session.recv_data().await.unwrap().unwrap();
        }
        assert_eq!(drain_acks(&mut server_io).await.last(), Some(&320));

        write_data_frames(&mut server_io, 65..=320, 8000).await;
        for _ in 65..=320 {
            session.recv_data().await.unwrap().unwrap();
        }
    }

    /// A reader taking 1 ms per 8000-byte packet (8 MB/s) keeps its base window
    /// over whole blocks: every ACK stays within 64 packets of what it retrieved.
    #[tokio::test(start_paused = true)]
    async fn slow_reader_keeps_its_base_window() {
        let (client_io, mut server_io) = tokio::io::duplex(4 * 1024 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), GROWING);
        let session = mux.open_session().expect("open sid 0");
        let _ = read_smp_frame(&mut server_io).await;

        for (seqs, advertised) in [(1..=64, 128), (65..=128, 192)] {
            write_data_frames(&mut server_io, seqs, 8000).await;
            for _ in 0..64 {
                tokio::time::advance(Duration::from_millis(1)).await;
                session.recv_data().await.unwrap().unwrap();
            }
            assert_eq!(drain_acks(&mut server_io).await.last(), Some(&advertised));
        }
    }

    /// A reader polling from a thread outside any runtime reads the standard clock.
    #[tokio::test]
    async fn reader_outside_a_runtime_grows_its_window() {
        let (client_io, mut server_io) = tokio::io::duplex(4 * 1024 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), GROWING);
        let session = mux.open_session().expect("open sid 0");
        let _ = read_smp_frame(&mut server_io).await;
        write_data_frames(&mut server_io, 1..=64, 8000).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.recv_queue_len() < 64 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all 64 packets queued");

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..64 {
                    session.try_recv_data().unwrap().expect("packet queued");
                }
            });
        });
        assert_eq!(drain_acks(&mut server_io).await.last(), Some(&320));
    }

    /// A reader acknowledges what it retrieves alike whether the driver task reads
    /// the stream for it or, while a response streams, the reader reads it itself
    /// (`MC-SMP 3.1.5.2.3`): a fixed window two packets at a time, a grown one once
    /// the reader keeps up. A peer holding to its window would otherwise stall a
    /// streamed response.
    #[tokio::test(start_paused = true)]
    async fn a_reader_acknowledges_what_it_retrieves_whoever_reads_the_stream() {
        for streaming in [false, true] {
            let read_by_driver = |sent: usize| if streaming { 0 } else { sent };
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let session = mux.open_session().unwrap();
            let _ = read_smp_frame(&mut server_io).await; // SYN
            session.set_streaming(streaming);
            write_data_frames(&mut server_io, 1..=4, 8).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(
                session.recv_queue_len(),
                read_by_driver(4),
                "streaming: {streaming}"
            );
            for _ in 0..4 {
                session.recv_data().await.unwrap().unwrap();
            }
            assert_eq!(
                drain_acks(&mut server_io).await,
                [6, 8],
                "streaming: {streaming}"
            );

            let (client_io, mut server_io) = tokio::io::duplex(4 * 1024 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), GROWING);
            let session = mux.open_session().unwrap();
            let _ = read_smp_frame(&mut server_io).await; // SYN
            session.set_streaming(streaming);
            write_data_frames(&mut server_io, 1..=64, 8000).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(
                session.recv_queue_len(),
                read_by_driver(64),
                "streaming: {streaming}"
            );
            for _ in 0..64 {
                session.recv_data().await.unwrap().unwrap();
            }
            assert_eq!(
                drain_acks(&mut server_io).await.last(),
                Some(&320),
                "streaming: {streaming}"
            );
        }
    }

    /// A reader that finds the stream held as it acknowledges leaves its ACK to the
    /// driver task, which writes it once the stream is free, whoever reads the
    /// stream: dropped, it would leave the peer waiting on its window for good.
    #[tokio::test]
    async fn a_reader_leaves_its_ack_to_the_driver_while_the_stream_is_held() {
        for streaming in [false, true] {
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let session = mux.open_session().unwrap();
            let _ = read_smp_frame(&mut server_io).await; // SYN
            write_data_frames(&mut server_io, 1..=2, 8).await;
            wait_queued(&session, 2).await;
            session.set_streaming(streaming);
            // Held on another thread, as another session's reader there holds it.
            let cell = mux.read_cell().unwrap();
            let (held_tx, held_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let holder = std::thread::spawn(move || {
                let _held = cell.io.lock().unwrap();
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            held_rx.recv().unwrap();

            // Two packets retrieved reach the ACK threshold of a 4-packet window.
            for _ in 0..2 {
                session.try_recv_data().unwrap().unwrap();
            }
            assert!(
                mux.shared.has_queued_cmds(),
                "streaming: {streaming}: the ACK is queued for the driver task"
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(50), read_smp_frame(&mut server_io))
                    .await
                    .is_err(),
                "streaming: {streaming}: nothing is written while the stream is held"
            );

            release_tx.send(()).unwrap();
            holder.join().unwrap();
            mux.shared.wake_driver();
            let (ack, _) =
                tokio::time::timeout(Duration::from_secs(5), read_smp_frame(&mut server_io))
                    .await
                    .expect("the driver task writes the ACK");
            assert_eq!(ack, SmpHeader::ack(0, 0, 6), "streaming: {streaming}");
            assert!(!mux.shared.has_queued_cmds());
        }
    }

    #[tokio::test]
    async fn data_piggybacks_wndw_and_elides_redundant_ack() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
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
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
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
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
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

    /// A send cancelled, or past its deadline, before it starts fails without
    /// writing or queueing its frame, though the writer is idle and credit free:
    /// written inline, the request would reach the server after all.
    #[tokio::test]
    async fn a_send_cancelled_or_late_before_it_starts_writes_nothing() {
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let cancel = CancelHandle::new();
        cancel.cancel();
        let sent = s.send_data(b"cancelled", None, Some(&cancel)).await;
        assert!(
            matches!(&sent, Err(Error::OperationCancelledError(m))
                if m == "SMP send cancelled before window credit acquired"),
            "{sent:?}"
        );
        let sent = s.send_data(b"late", Some(Instant::now()), None).await;
        assert!(
            matches!(&sent, Err(Error::TimeoutError(TimeoutErrorType::String(m)))
                if m == "Timed out waiting for SMP send window"),
            "{sent:?}"
        );
        assert_eq!(
            mux.data_frame_paths(),
            (0, 0),
            "nothing was written or queued"
        );
    }

    /// Cancels `cancel` as it accepts the first bytes after the SYN.
    struct CancelOnData {
        inner: DuplexStream,
        cancel: CancelHandle,
        accepted: usize,
    }

    impl AsyncRead for CancelOnData {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for CancelOnData {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.accepted >= SMP_HEADER_SIZE {
                self.cancel.cancel();
            }
            let polled = Pin::new(&mut self.inner).poll_write(cx, buf);
            if let Poll::Ready(Ok(n)) = polled {
                self.accepted += n;
            }
            polled
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for CancelOnData {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    /// A cancel that lands while its frame is written inline wins, as for a
    /// queued frame found written: the frame is on the wire, and the sender
    /// hears that the request was cancelled after it was sent.
    #[tokio::test]
    async fn a_cancel_landing_during_an_inline_write_wins() {
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let cancel = CancelHandle::new();
        let child = cancel.child_handle();
        let stream = CancelOnData {
            inner: client_io,
            cancel,
            accepted: 0,
        };
        let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let sent = s.send_data(b"raced", None, Some(&child)).await;
        assert!(
            matches!(&sent, Err(Error::OperationCancelledError(m))
                if m == "SMP send cancelled while flushing frame"),
            "{sent:?}"
        );
        assert_eq!(mux.data_frame_paths(), (1, 0), "written inline");
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (1, &b"raced"[..]));
    }

    /// Spends `session`'s initial send window of four packets, reading each frame.
    async fn spend_window(session: &SmpSession, server_io: &mut DuplexStream) {
        for seq in 1..=INITIAL_SMP_WINDOW {
            session
                .send_data(&[seq as u8; 8], None, None)
                .await
                .unwrap();
            let (hdr, _) = read_smp_frame(server_io).await;
            assert_eq!(hdr.seqnum, seq);
        }
    }

    /// A frame its sender did not ask to write inline is written on the sender's
    /// thread once the credit it suspended for comes: the sender waited anyway,
    /// and a hand-off to the driver task would add a wake. The send reports the
    /// wait.
    #[tokio::test]
    async fn a_send_suspended_for_the_peers_credit_is_written_inline() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        spend_window(&session, &mut server_io).await;

        let send = session.send_data_with_hook(b"fifth", None, None, false, false, || {});
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending(), "out of credit");
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await;
        let sent = send.await;
        assert!(matches!(sent, Ok(true)), "{sent:?}");
        assert_eq!(mux.data_frame_paths(), (5, 0), "(inline, queued)");
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (5, &b"fifth"[..]));
    }

    /// A send out of credit whose `ACK` already arrived, read by the sender itself
    /// while a response streams, completes without suspending: it never yielded,
    /// so it neither counts as waiting for the peer nor is written inline.
    /// Otherwise a long message could be written whole without yielding.
    #[tokio::test]
    async fn a_wait_ended_by_an_ack_already_arrived_does_not_count() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let streaming = mux.open_session().unwrap();
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1
        streaming.set_streaming(true);
        for seq in 1..=INITIAL_SMP_WINDOW {
            session
                .send_data(&[seq as u8; 8], None, None)
                .await
                .unwrap();
            let (hdr, _) = read_smp_frame(&mut server_io).await;
            assert_eq!((hdr.sid, hdr.seqnum), (1, seq));
        }
        write_smp_frame(&mut server_io, SmpHeader::ack(1, 0, 6), &[]).await;

        let sent = session
            .send_data_with_hook(b"fifth", None, None, false, false, || {})
            .now_or_never();
        assert!(matches!(sent, Some(Ok(false))), "{sent:?}");
        assert_eq!(mux.data_frame_paths(), (4, 1), "(inline, queued)");
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (5, &b"fifth"[..]));
    }

    /// A send parked for credit and cancelled before it runs again fails without
    /// writing or queueing its frame, though the credit came meanwhile.
    #[tokio::test]
    async fn a_parked_send_cancelled_as_its_credit_comes_writes_nothing() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        spend_window(&session, &mut server_io).await;

        let cancel = CancelHandle::new();
        let send = session.send_data_with_hook(b"fifth", None, Some(&cancel), false, false, || {});
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending(), "out of credit");
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await;
        wait_for_peer_window(&session, 6).await;
        cancel.cancel();
        let sent = send.await;
        assert!(
            matches!(sent, Err(Error::OperationCancelledError(_))),
            "{sent:?}"
        );
        assert_eq!(mux.data_frame_paths(), (4, 0), "nothing written or queued");
    }

    /// A send parked for credit whose deadline passes before it runs again fails
    /// without writing or queueing its frame, though the credit came meanwhile.
    #[tokio::test(start_paused = true)]
    async fn a_parked_send_past_its_deadline_as_its_credit_comes_writes_nothing() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        spend_window(&session, &mut server_io).await;

        let deadline = Instant::now() + Duration::from_secs(1);
        let send = session.send_data_with_hook(b"fifth", Some(deadline), None, false, false, || {});
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending(), "out of credit");
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await;
        wait_for_peer_window(&session, 6).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        let sent = send.await;
        assert!(matches!(sent, Err(Error::TimeoutError(_))), "{sent:?}");
        assert_eq!(mux.data_frame_paths(), (4, 0), "nothing written or queued");
    }

    fn strict_schannel(
        inner: DuplexStream,
        violation: &Arc<AtomicBool>,
    ) -> StrictSchannelMockStream {
        StrictSchannelMockStream {
            inner,
            max_chunk: 7,
            pending_every: 3,
            write_calls: 0,
            write_in_progress: false,
            flush_during_pending_write: Arc::clone(violation),
        }
    }

    /// A frame written on its sender's thread after a credit wait, which the stream
    /// takes only in part, is finished by the driver task: a sender awaiting the
    /// write hears that it waited for the peer once the frame is on the wire, and
    /// the frame was committed once.
    #[tokio::test]
    async fn a_frame_written_after_a_credit_wait_and_finished_by_the_driver_reports_the_wait() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let violation = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(strict_schannel(client_io, &violation)),
            INITIAL_SMP_WINDOW,
        );
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        spend_window(&session, &mut server_io).await;

        let commits = AtomicUsize::new(0);
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let send = session.send_data_with_hook(payload, None, None, true, false, || {
            commits.fetch_add(1, Ordering::SeqCst);
        });
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending(), "out of credit");
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await;
        let sent = send.await;
        assert!(matches!(sent, Ok(true)), "{sent:?}");
        assert_eq!(commits.load(Ordering::SeqCst), 1);
        assert_eq!(mux.data_frame_paths(), (5, 0), "(inline, queued)");
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (5, &payload[..]));
        assert!(!violation.load(Ordering::SeqCst));
    }

    /// A cancel that lands as a frame written after a credit wait is committed
    /// wins, as for any frame found written: the driver task still finishes the
    /// frame, and the sender hears that its request was cancelled after it was
    /// sent.
    #[tokio::test]
    async fn a_cancel_as_a_frame_written_after_a_credit_wait_commits_wins() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let violation = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(strict_schannel(client_io, &violation)),
            INITIAL_SMP_WINDOW,
        );
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        spend_window(&session, &mut server_io).await;

        let cancel = CancelHandle::new();
        let child = cancel.child_handle();
        let commits = AtomicUsize::new(0);
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let send = session.send_data_with_hook(payload, None, Some(&child), true, false, || {
            commits.fetch_add(1, Ordering::SeqCst);
            cancel.cancel();
        });
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending(), "out of credit");
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await;
        let sent = send.await;
        assert!(
            matches!(&sent, Err(Error::OperationCancelledError(m))
                if m == "SMP send cancelled while flushing frame"),
            "{sent:?}"
        );
        assert_eq!(commits.load(Ordering::SeqCst), 1);
        assert_eq!(mux.data_frame_paths(), (5, 0), "(inline, queued)");
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (5, &payload[..]));
        assert!(!violation.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn zero_byte_data_and_coalesced_over_32k_and_split_payloads() {
        let (client_io, mut server_io) = tokio::io::duplex(512 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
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

    /// `FIN` never overtakes `DATA` committed before it (`MC-SMP 3.1.4.4`): the
    /// frame is still queued for the driver task, unwritten, when the session
    /// closes.
    #[tokio::test]
    async fn fin_never_overtakes_committed_data_and_sid_not_reused_before_peer_fin() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        assert_eq!(s0.sid(), 0);
        let _ = read_smp_frame(&mut server_io).await; // SYN 0

        queue_data(&s0, b"one")
            .now_or_never()
            .expect("send credit is free")
            .unwrap();
        assert!(mux.shared.has_queued_cmds(), "the DATA is not written yet");
        s0.close().await.unwrap();
        drop(s0);

        let (f1, p1) = read_smp_frame(&mut server_io).await;
        let (f2, p2) = read_smp_frame(&mut server_io).await;
        assert_eq!(f1, SmpHeader::data(0, 3, 1, 4).unwrap());
        assert_eq!(p1, b"one");
        assert_eq!(f2, SmpHeader::fin(0, 1, 4));
        assert!(p2.is_empty());
        assert_eq!(mux.data_frame_paths(), (0, 1), "(inline, queued)");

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
        // Case 1: Server sends SYN (MC-SMP 3.3.3.1), on an open session's SID, so
        // only the SYN check rejects it.
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await;
        write_smp_frame(&mut server_io, SmpHeader::syn(0, 4), &[]).await;
        let error = s0.recv_data().await.unwrap_err();
        assert!(
            matches!(&error, Error::ProtocolError(m) if m.contains("unexpected SMP SYN")),
            "{error}"
        );
        assert_eq!(
            error.to_string().matches("Protocol Error").count(),
            1,
            "{error}"
        );
        assert!(mux.is_dead());

        // Case 2: Server sends DATA for unknown SID (MC-SMP 3.1.5.1)
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await;
        write_smp_frame(&mut server_io, SmpHeader::data(42, 1, 1, 4).unwrap(), b"x").await;
        assert!(matches!(s0.recv_data().await, Err(Error::ProtocolError(_))));
        assert!(mux.is_dead());
    }

    /// How the client answers a row of
    /// `server_frames_follow_every_mc_smp_receive_rule`.
    #[derive(Debug, PartialEq)]
    enum Verdict {
        /// The transport fails with this protocol error.
        Fails(String),
        /// The stream ends inside a frame, a disconnect rather than a packet
        /// (`MC-SMP 3.1.7`): the transport fails with this message.
        Disconnects(String),
        /// Every frame is accepted.
        Accepted,
        /// Anything else, as observed.
        Unexpected(String),
    }

    /// The state session 0 is in when a row's frames arrive.
    #[derive(Clone, Copy)]
    enum Session0 {
        Open,
        /// Its `FIN` was written (`MC-SMP 3.1.4.4`).
        FinSent,
    }

    /// `MC-SMP 2.2.1`: a header whose LENGTH is given, built without the client's
    /// encoder.
    fn raw_header(flags: u8, sid: u16, length: u32, seq: u32, wndw: u32) -> Vec<u8> {
        let mut bytes = vec![0x53, flags];
        bytes.extend_from_slice(&sid.to_le_bytes());
        bytes.extend_from_slice(&length.to_le_bytes());
        bytes.extend_from_slice(&seq.to_le_bytes());
        bytes.extend_from_slice(&wndw.to_le_bytes());
        bytes
    }

    fn raw_frame(flags: u8, sid: u16, seq: u32, wndw: u32, payload: &[u8]) -> Vec<u8> {
        let length = u32::try_from(16 + payload.len()).unwrap();
        let mut bytes = raw_header(flags, sid, length, seq, wndw);
        bytes.extend_from_slice(payload);
        bytes
    }

    /// MC-SMP's receive rules for a client (2.2.1-2.2.5, 3.1.5.1-3.1.5.2, 3.1.7,
    /// 3.3.3.1), one row per cell: a packet type against SID, SEQNUM, WNDW, LENGTH,
    /// FLAGS and the session's state. Session 0 is open with the spec's window of 4
    /// packets, or in FIN SENT once its `FIN` is written; a server `FIN` among a
    /// row's frames moves it to FIN RECEIVED, or recycles it from FIN SENT. A
    /// `DATA` frame on session 1 behind each row's frames shows that all of them
    /// were accepted.
    ///
    /// A MUST, or a packet that section 2 forbids (3.1.7), fails the transport, and
    /// so does every SHOULD here; the one MAY, a `FIN` `SEQNUM` other than the last
    /// `DATA`'s, is accepted.
    #[tokio::test]
    async fn server_frames_follow_every_mc_smp_receive_rule() {
        use Session0::{FinSent, Open};
        use Verdict::{Accepted, Disconnects};
        const SYN: u8 = 1;
        const ACK: u8 = 2;
        const FIN: u8 = 4;
        const DATA: u8 = 8;
        let fails = |message: &str| Verdict::Fails(message.to_string());
        let ack = |seq, wndw| raw_frame(ACK, 0, seq, wndw, &[]);
        let fin = |seq, wndw| raw_frame(FIN, 0, seq, wndw, &[]);
        let data = |seq, wndw| raw_frame(DATA, 0, seq, wndw, b"x");
        let empty_data = |seqs: std::ops::RangeInclusive<u32>| {
            seqs.map(|seq| raw_frame(DATA, 0, seq, 4, &[]))
                .collect::<Vec<_>>()
                .concat()
        };
        let mut bad_smid = data(1, 4);
        bad_smid[0] = 0x52;
        assert_eq!(MAX_SMP_FRAME_LENGTH, 262_160);

        let rows: Vec<(&str, Session0, Vec<u8>, Verdict)> = vec![
            // Header.
            (
                "2.2.1 MUST: SMID is 0x53",
                Open,
                bad_smid,
                fails("Invalid SMP SMID: expected 0x53, got 0x52"),
            ),
            (
                "2.2.1.1: FLAGS names a packet type",
                Open,
                raw_frame(0x00, 0, 0, 4, &[]),
                fails(
                    "Invalid SMP control flags: 0x00 (MC-SMP 2.2.1.1 requires exactly one of SYN/ACK/FIN/DATA)",
                ),
            ),
            (
                "2.2.1.1 MUST NOT: SYN with ACK",
                Open,
                raw_frame(0x03, 0, 0, 4, &[]),
                fails(
                    "Invalid SMP control flags: 0x03 (MC-SMP 2.2.1.1 requires exactly one of SYN/ACK/FIN/DATA)",
                ),
            ),
            (
                "2.2.1.1 MUST NOT: ACK with FIN",
                Open,
                raw_frame(0x06, 0, 0, 4, &[]),
                fails(
                    "Invalid SMP control flags: 0x06 (MC-SMP 2.2.1.1 requires exactly one of SYN/ACK/FIN/DATA)",
                ),
            ),
            (
                "2.2.1.1 MUST NOT: FIN with DATA",
                Open,
                raw_frame(0x0C, 0, 0, 4, &[]),
                fails(
                    "Invalid SMP control flags: 0x0c (MC-SMP 2.2.1.1 requires exactly one of SYN/ACK/FIN/DATA)",
                ),
            ),
            (
                "2.2.1.1: an undefined flag",
                Open,
                raw_frame(0x80, 0, 0, 4, &[]),
                fails(
                    "Invalid SMP control flags: 0x80 (MC-SMP 2.2.1.1 requires exactly one of SYN/ACK/FIN/DATA)",
                ),
            ),
            (
                "2.2.2 MUST: SYN LENGTH is 16",
                Open,
                raw_header(SYN, 0, 17, 0, 4),
                fails("Invalid SMP Syn LENGTH: expected 16, got 17"),
            ),
            (
                "2.2.3 MUST: ACK LENGTH is 16",
                Open,
                raw_header(ACK, 0, 15, 0, 4),
                fails("Invalid SMP Ack LENGTH: expected 16, got 15"),
            ),
            (
                "2.2.4 MUST: FIN LENGTH is 16",
                Open,
                raw_header(FIN, 0, 32, 0, 4),
                fails("Invalid SMP Fin LENGTH: expected 16, got 32"),
            ),
            (
                "2.2.5 MUST: DATA LENGTH is at least 16",
                Open,
                raw_header(DATA, 0, 15, 1, 4),
                fails("Invalid SMP DATA LENGTH: 15 < 16"),
            ),
            (
                "Client limit: DATA longer than the largest frame it reads",
                Open,
                raw_header(DATA, 0, 262_161, 1, 4),
                fails("SMP DATA LENGTH 262161 exceeds maximum supported frame size 262160"),
            ),
            (
                "2.2.5: an empty DATA",
                Open,
                raw_frame(DATA, 0, 1, 4, &[]),
                Accepted,
            ),
            (
                "3.1.7: a header cut short by the end of the stream",
                Open,
                data(1, 4)[..10].to_vec(),
                Disconnects("Connection closed by server while reading SMP header".to_string()),
            ),
            (
                "3.1.7: a payload cut short by the end of the stream",
                Open,
                raw_frame(DATA, 0, 1, 4, b"abcdef")[..19].to_vec(),
                Disconnects(
                    "Connection closed by server while reading SMP DATA payload".to_string(),
                ),
            ),
            // SYN.
            (
                "3.1.5.1 MUST: SYN for an established session",
                Open,
                raw_frame(SYN, 0, 0, 4, &[]),
                fails("Client received unexpected SMP SYN for session 0 (MC-SMP 3.3.3.1)"),
            ),
            (
                "3.3.3.1 SHOULD: SYN for a new SID",
                Open,
                raw_frame(SYN, 2, 0, 4, &[]),
                fails("Client received unexpected SMP SYN for session 2 (MC-SMP 3.3.3.1)"),
            ),
            // ACK.
            (
                "3.1.5.1 MUST: ACK for an unknown SID",
                Open,
                raw_frame(ACK, 99, 0, 4, &[]),
                fails("Received SMP Ack for unknown session 99 (MC-SMP 3.1.5.1)"),
            ),
            (
                "3.1.5.1.2: ACK with the last DATA SEQNUM and a wider WNDW",
                Open,
                ack(0, 6),
                Accepted,
            ),
            (
                "3.1.5.1.2: ACK after DATA carries that DATA's SEQNUM",
                Open,
                [data(1, 4), ack(1, 4)].concat(),
                Accepted,
            ),
            (
                "3.1.5.1.2 MUST: ACK SEQNUM other than the last DATA's",
                Open,
                ack(5, 4),
                fails("SMP ACK SEQNUM mismatch on session 0: expected 0, got 5 (MC-SMP 3.1.5.1.2)"),
            ),
            (
                "3.1.5.1 MUST: ACK WNDW below the window the server granted",
                Open,
                ack(0, 3),
                fails("SMP ACK WNDW regressed on session 0 (got 3, current 4)"),
            ),
            (
                "3.1.5.2.1: an ACK sets the server's window",
                Open,
                [ack(0, 6), data(1, 5)].concat(),
                fails("SMP DATA WNDW regressed on session 0 (got 5, current 6)"),
            ),
            (
                "3.1.5.2.1: DATA sets the server's window",
                Open,
                [data(1, 6), ack(1, 5)].concat(),
                fails("SMP ACK WNDW regressed on session 0 (got 5, current 6)"),
            ),
            ("3.1.5.1.2: ACK in FIN SENT", FinSent, ack(0, 6), Accepted),
            (
                "3.1.5.2.1: an ACK in FIN SENT sets the server's window",
                FinSent,
                [ack(0, 6), data(1, 5)].concat(),
                fails("SMP DATA WNDW regressed on session 0 (got 5, current 6)"),
            ),
            (
                "3.1.5.2.2: ACK in FIN SENT after DATA the client ignored",
                FinSent,
                [data(1, 4), ack(1, 4)].concat(),
                Accepted,
            ),
            (
                "3.1.5.1.2 MUST: ACK SEQNUM other than the last DATA's in FIN SENT",
                FinSent,
                ack(1, 4),
                fails("SMP ACK SEQNUM mismatch on session 0: expected 0, got 1 (MC-SMP 3.1.5.1.2)"),
            ),
            (
                "3.1.5.2.1: DATA the client ignored still sets the server's window",
                FinSent,
                [data(1, 6), ack(1, 5)].concat(),
                fails("SMP ACK WNDW regressed on session 0 (got 5, current 6)"),
            ),
            (
                "3.1.5.1 MUST: ACK WNDW regressed in FIN SENT",
                FinSent,
                ack(0, 3),
                fails("SMP ACK WNDW regressed on session 0 (got 3, current 4)"),
            ),
            (
                "3.1.5.1.2 SHOULD: ACK in FIN RECEIVED",
                Open,
                [fin(0, 4), ack(0, 4)].concat(),
                fails("SMP ACK received on session 0 in state FinReceived (MC-SMP 3.1.5.1.2)"),
            ),
            (
                "3.1.5.1 MUST: ACK after both sides' FIN",
                FinSent,
                [fin(0, 4), ack(0, 4)].concat(),
                fails("Received SMP Ack for unknown session 0 (MC-SMP 3.1.5.1)"),
            ),
            // FIN.
            (
                "3.1.5.1 MUST: FIN for an unknown SID",
                Open,
                raw_frame(FIN, 99, 0, 4, &[]),
                fails("Received SMP Fin for unknown session 99 (MC-SMP 3.1.5.1)"),
            ),
            (
                "3.1.5.1.3: FIN moves an established session to FIN RECEIVED",
                Open,
                fin(0, 4),
                Accepted,
            ),
            (
                "2.2.1 SHOULD, 3.1.5.1.3 MAY: FIN SEQNUM other than the last DATA's, at the window's edge",
                Open,
                fin(4, 4),
                Accepted,
            ),
            (
                "3.1.5.1 MUST: FIN SEQNUM beyond the window",
                Open,
                fin(5, 4),
                fails(
                    "SMP FIN SEQNUM 5 exceeded receive window 4 on session 0 in state Established (MC-SMP 3.1.5.1)",
                ),
            ),
            (
                "3.1.5.1 MUST: FIN WNDW below the window the server granted",
                Open,
                fin(0, 3),
                fails("SMP FIN WNDW regressed on session 0 (got 3, current 4)"),
            ),
            (
                "3.1.5.1.3 SHOULD: FIN in FIN RECEIVED",
                Open,
                [fin(0, 4), fin(0, 4)].concat(),
                fails(
                    "Duplicate SMP FIN received on session 0 in state FinReceived (MC-SMP 3.1.5.1.3)",
                ),
            ),
            (
                "3.1.5.1.3: FIN in FIN SENT closes the session",
                FinSent,
                fin(0, 4),
                Accepted,
            ),
            (
                "3.1.5.2.2: FIN in FIN SENT after DATA the client ignored carries its SEQNUM",
                FinSent,
                [data(1, 4), fin(1, 4)].concat(),
                Accepted,
            ),
            (
                "2.2.1: FIN at the window's edge, after ignored DATA used all of it",
                FinSent,
                [empty_data(1..=4), fin(4, 4)].concat(),
                Accepted,
            ),
            (
                "3.1.5.1 MUST: FIN SEQNUM beyond the window in FIN SENT",
                FinSent,
                fin(5, 4),
                fails(
                    "SMP FIN SEQNUM 5 exceeded receive window 4 on session 0 in state FinSent (MC-SMP 3.1.5.1)",
                ),
            ),
            (
                "3.1.5.1 MUST: FIN WNDW regressed in FIN SENT",
                FinSent,
                fin(0, 3),
                fails("SMP FIN WNDW regressed on session 0 (got 3, current 4)"),
            ),
            (
                "3.1.5.1 MUST: FIN after both sides' FIN",
                FinSent,
                [fin(0, 4), fin(0, 4)].concat(),
                fails("Received SMP Fin for unknown session 0 (MC-SMP 3.1.5.1)"),
            ),
            // DATA.
            (
                "3.1.5.1 MUST: DATA for an unknown SID",
                Open,
                raw_frame(DATA, 99, 1, 4, b"x"),
                fails("Received SMP Data for unknown session 99 (MC-SMP 3.1.5.1)"),
            ),
            ("3.1.5.1.1: DATA in sequence", Open, data(1, 4), Accepted),
            (
                "3.1.5.1.1 MUST: DATA SEQNUM other than the last plus one",
                Open,
                data(2, 4),
                fails("SMP DATA SEQNUM out of order on session 0: expected 1, got 2"),
            ),
            (
                "3.1.5.1 MUST: DATA WNDW below the window the server granted",
                Open,
                data(1, 3),
                fails("SMP DATA WNDW regressed on session 0 (got 3, current 4)"),
            ),
            (
                "3.1.5.1 MUST: DATA beyond the window the client advertised",
                Open,
                empty_data(1..=5),
                fails("SMP DATA SEQNUM 5 exceeded receive window 4 on session 0"),
            ),
            (
                "3.1.5.1.1: DATA in FIN SENT is ignored",
                FinSent,
                data(1, 4),
                Accepted,
            ),
            (
                "2.2.1 MUST, 3.1.7: DATA out of sequence in FIN SENT",
                FinSent,
                data(2, 4),
                fails("SMP DATA SEQNUM out of order on session 0: expected 1, got 2"),
            ),
            (
                "3.1.5.1 MUST: DATA WNDW regressed in FIN SENT",
                FinSent,
                data(1, 3),
                fails("SMP DATA WNDW regressed on session 0 (got 3, current 4)"),
            ),
            (
                "3.1.5.1 MUST: DATA beyond the window in FIN SENT",
                FinSent,
                empty_data(1..=5),
                fails("SMP DATA SEQNUM 5 exceeded receive window 4 on session 0"),
            ),
            (
                "3.1.5.1.1 SHOULD: DATA in FIN RECEIVED",
                Open,
                [fin(0, 4), data(1, 4)].concat(),
                fails("SMP DATA received on session 0 in state FinReceived (MC-SMP 3.1.5.1.1)"),
            ),
            (
                "3.1.5.1 MUST: DATA after both sides' FIN",
                FinSent,
                [fin(0, 4), data(1, 4)].concat(),
                fails("Received SMP Data for unknown session 0 (MC-SMP 3.1.5.1)"),
            ),
        ];

        let mut failures = Vec::new();
        for (rule, session0, frames, expected) in rows {
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let s0 = mux.open_session().unwrap();
            let s1 = mux.open_session().unwrap();
            for _ in 0..2 {
                let _ = read_smp_frame(&mut server_io).await; // SYN
            }
            if let FinSent = session0 {
                s0.close().await.unwrap();
                assert_eq!(
                    read_smp_frame(&mut server_io).await.0,
                    SmpHeader::fin(0, 0, 4)
                );
            }
            if let Disconnects(_) = expected {
                server_io.write_all(&frames).await.unwrap();
                server_io.shutdown().await.unwrap();
            } else {
                // One write, which the client reads none of before it completes.
                let sentinel = raw_frame(DATA, 1, 1, 4, b"sentinel");
                server_io
                    .write_all(&[frames, sentinel].concat())
                    .await
                    .unwrap();
            }
            let observed = match tokio::time::timeout(Duration::from_secs(5), s1.recv_data()).await
            {
                Ok(Ok(Some(payload))) if payload.as_ref() == b"sentinel" && !mux.is_dead() => {
                    Accepted
                }
                Ok(Err(Error::ProtocolError(message))) => Verdict::Fails(message),
                Ok(Err(Error::ConnectionClosed(message))) => Disconnects(message),
                other => Verdict::Unexpected(format!("{other:?}")),
            };
            if observed != expected {
                failures.push(format!(
                    "{rule}\n  expected {expected:?}\n  observed {observed:?}"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[tokio::test]
    async fn transport_eof_fires_failure_hook_and_wakes_all_sessions() {
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let hook_fired = Arc::new(AtomicUsize::new(0));
        let hook_clone = Arc::clone(&hook_fired);
        mux.set_on_physical_failure(move |_| {
            hook_clone.fetch_add(1, Ordering::SeqCst);
        });

        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1
        drop(server_io);

        // With nothing left to write, the driver task's read finds the end of
        // stream: queued frames would meet the closed peer as a write error first.
        for session in [&s0, &s1] {
            let error = session.recv_data().await;
            assert!(
                matches!(&error, Err(Error::ConnectionClosed(m))
                    if m == "Connection closed by server while reading SMP header"),
                "{error:?}"
            );
        }
        assert!(mux.is_dead());
        assert_eq!(hook_fired.load(Ordering::SeqCst), 1);
    }

    /// A session that retires the connection, because its request may still run,
    /// keeps it from recovering however the failure is published (here by the
    /// driver task, for the retirement's abort or the peer's end of stream): the
    /// failure hook's probe answers that it was retired, also when the retirement
    /// lands after the failure was published, while the hook decides. A
    /// retirement requested first is also the failure reported.
    #[tokio::test]
    async fn a_requested_retirement_is_the_failure_reported() {
        for retired_first in [true, false] {
            let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let s0 = Arc::new(mux.open_session().unwrap());
            let _ = read_smp_frame(&mut server_io).await; // SYN
            let reported = Arc::new(std::sync::Mutex::new(None));
            let (slot, session) = (Arc::clone(&reported), Arc::clone(&s0));
            mux.set_on_physical_failure(move |retired| {
                session.retire_connection();
                *slot.lock().unwrap() = Some(retired());
            });

            if retired_first {
                s0.retire_connection();
                assert!(mux.is_dead(), "dead as soon as the retirement is requested");
            }
            drop(server_io);
            driver_ended(&mux).await;
            assert_eq!(
                *reported.lock().unwrap(),
                Some(true),
                "retired first: {retired_first}"
            );
            let error = s0.recv_data().await;
            assert!(
                matches!(
                    &error,
                    Err(Error::ConnectionClosed(message))
                        if message.contains("retired") == retired_first
                ),
                "retired first: {retired_first}: {error:?}"
            );
        }
    }

    /// Waits for the driver task to end. Only the task holds the stream strongly,
    /// and it publishes how it ended before it lets the stream go.
    async fn driver_ended(mux: &SmpMultiplexer) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while mux.read_cell().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the driver task ends");
    }

    /// A failure hook registered after the driver published the failure still runs,
    /// once, and its probe still answers whether a session retired the connection:
    /// the driver task can fail before its caller registers the hook.
    #[tokio::test]
    async fn a_failure_hook_registered_after_the_failure_runs_once() {
        for retired in [false, true] {
            let (client_io, server_io) = tokio::io::duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let session = mux.open_session().unwrap();
            // The peer's end of stream, or a retirement, ends the driver task.
            let _peer = if retired {
                session.retire_connection();
                Some(server_io)
            } else {
                drop(server_io);
                None
            };
            driver_ended(&mux).await;
            assert!(mux.is_dead());

            let probes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = Arc::clone(&probes);
            mux.set_on_physical_failure(move |retired| seen.lock().unwrap().push(retired()));
            assert_eq!(*probes.lock().unwrap(), [retired], "retired: {retired}");
            mux.abort();
            assert_eq!(probes.lock().unwrap().len(), 1, "retired: {retired}");
        }
    }

    /// The failure hook runs exactly once however its registration races the
    /// driver task's first poll: registered right after `start`, as
    /// `MarsConnection` registers it, on a runtime whose other workers can run the
    /// task first and find the end of stream.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failure_hook_registered_right_after_start_never_misses_an_immediate_eof() {
        for iteration in 0..1000 {
            let (client_io, server_io) = tokio::io::duplex(1024);
            drop(server_io);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let fired = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&fired);
            mux.set_on_physical_failure(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
            });
            driver_ended(&mux).await;
            assert_eq!(fired.load(Ordering::SeqCst), 1, "iteration {iteration}");
        }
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
        fn delimits_writes(&self) -> bool {
            false
        }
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
        let mux = SmpMultiplexer::start(Box::new(mock), INITIAL_SMP_WINDOW);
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

    /// A request on an idle session is written on the sender's thread, stamped as
    /// the driver task would stamp it (`MC-SMP 2.2.1`, `3.1.5.2.1`): its send is
    /// done on its first poll, before the task runs.
    #[tokio::test]
    async fn a_request_on_an_idle_session_is_written_without_the_driver() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let sent = session.send_data(b"request", None, None).now_or_never();
        assert!(matches!(sent, Some(Ok(()))), "{sent:?}");
        let mut frame = [0u8; SMP_HEADER_SIZE + 7];
        server_io.read_exact(&mut frame).await.unwrap();
        let expected_header: [u8; SMP_HEADER_SIZE] = [
            0x53, // SMID
            0x08, // FLAGS = DATA
            0x00, 0x00, // SID 0
            0x17, 0x00, 0x00, 0x00, // LENGTH = 16 + 7
            0x01, 0x00, 0x00, 0x00, // SEQNUM 1
            0x04, 0x00, 0x00, 0x00, // WNDW 4
        ];
        assert_eq!(frame[..SMP_HEADER_SIZE], expected_header);
        assert_eq!(&frame[SMP_HEADER_SIZE..], b"request");
    }

    /// A packet its sender does not ask to write inline is left to the driver task
    /// even when the writer is idle: a long message's sender builds the next packet
    /// meanwhile, which an inline write would make wait for the encryption and send.
    #[tokio::test]
    async fn a_packet_with_more_to_follow_is_left_to_the_driver_task() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let sent = session
            .send_data_with_hook(b"more", None, None, false, false, || {})
            .now_or_never();
        assert!(matches!(sent, Some(Ok(false))), "{sent:?}");
        assert!(mux.shared.has_queued_cmds(), "queued, not written");
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (1, &b"more"[..]));
    }

    /// A frame of a session whose earlier frame holds a send reservation queues
    /// behind it, however idle the writer and whatever the queued-command count,
    /// a hint read before the session's lock: written inline, it would take the
    /// earlier frame's place on the wire.
    #[tokio::test]
    async fn a_frame_behind_a_reserved_frame_of_its_session_queues() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        // A sender between reserving its frame and queuing it.
        let entry = mux.shared.get_session(0).unwrap();
        entry.core.lock().unwrap().reserved_sends += 1;
        assert!(!mux.shared.has_queued_cmds());

        let second = session.send_data(b"second", None, None);
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_pending(), "queued");
        second.await.unwrap();
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (1, &b"second"[..]));
    }

    /// A frame of another session queued for the driver task is not overtaken by
    /// one written inline: the task would otherwise wait for an idle writer that
    /// inline senders keep busy.
    #[tokio::test]
    async fn a_frame_queued_for_the_driver_is_not_overtaken_inline() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let queued = mux.open_session().unwrap();
        let other = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1
        let first = queued
            .send_data_with_hook(b"queued", None, None, false, false, || {})
            .now_or_never();
        assert!(matches!(first, Some(Ok(false))), "queued without waiting");

        let second = other.send_data(b"other", None, None);
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_pending(), "queued behind it");
        second.await.unwrap();
        for (sid, payload) in [(0, &b"queued"[..]), (1, b"other")] {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!((hdr.sid, body.as_slice()), (sid, payload));
        }
    }

    /// While the driver task waits for the stream, sessions leave it to the task:
    /// writing inline on and on, they could starve its queued work.
    #[tokio::test]
    async fn writers_leave_the_stream_to_a_driver_task_waiting_for_it() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        let cell = mux.read_cell().unwrap();
        cell.task_wanted.store(true, Ordering::SeqCst);

        let send = session.send_data(b"after the task", None, None);
        tokio::pin!(send);
        assert!(
            futures::poll!(&mut send).is_pending(),
            "queued for the task"
        );
        send.await.unwrap();
        let (_, body) = read_smp_frame(&mut server_io).await;
        assert_eq!(body, b"after the task");
        assert!(
            !cell.task_wanted.load(Ordering::SeqCst),
            "the task got the stream"
        );
    }

    /// A frame written inline that the stream takes only in part is finished by
    /// the driver task from the same bytes and never flushed mid-write, as
    /// `SchannelTlsStream` requires.
    #[tokio::test]
    async fn an_inline_write_the_stream_takes_in_part_is_finished_by_the_driver() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let violation = Arc::new(AtomicBool::new(false));
        let mock = StrictSchannelMockStream {
            inner: client_io,
            max_chunk: 7,
            pending_every: 3,
            write_calls: 0,
            write_in_progress: false,
            flush_during_pending_write: Arc::clone(&violation),
        };
        let mux = SmpMultiplexer::start(Box::new(mock), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";

        let send = session.send_data(payload, None, None);
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending(), "handed to the task");
        // The SYN took write calls 1-5; the frame's first call (6) took 7 bytes,
        // its second (7) was pending.
        let cell = mux.read_cell().unwrap();
        let cursor = match &cell.io.lock().unwrap().write {
            WriteState::Writing { cursor, .. } => *cursor,
            _ => panic!("the write is not left to the task mid-frame"),
        };
        assert_eq!(cursor, 7);
        drop(cell);
        send.await.unwrap();
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!(hdr, SmpHeader::data(0, payload.len(), 1, 4).unwrap());
        assert_eq!(body, payload);
        assert!(!violation.load(Ordering::SeqCst));
    }

    /// A frame written inline for a sender that does not wait for the write,
    /// which the stream takes only in part, is left to the driver task: the send
    /// returns at once, and the task finishes the frame from the same bytes before
    /// the session's next frame.
    #[tokio::test]
    async fn an_unawaited_inline_write_taken_in_part_returns_and_is_finished_by_the_driver() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let violation = Arc::new(AtomicBool::new(false));
        let mock = StrictSchannelMockStream {
            inner: client_io,
            max_chunk: 7,
            pending_every: 3,
            write_calls: 0,
            write_in_progress: false,
            flush_during_pending_write: Arc::clone(&violation),
        };
        let mux = SmpMultiplexer::start(Box::new(mock), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";

        let sent = session
            .send_data_with_hook(payload, None, None, false, true, || {})
            .now_or_never();
        assert!(matches!(sent, Some(Ok(false))), "{sent:?}");
        let cell = mux.read_cell().unwrap();
        let cursor = match &cell.io.lock().unwrap().write {
            WriteState::Writing { cursor, .. } => *cursor,
            _ => panic!("the write is not left to the task mid-frame"),
        };
        assert_eq!(cursor, 7);
        drop(cell);

        session.send_data(b"next", None, None).await.unwrap();
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!(hdr, SmpHeader::data(0, payload.len(), 1, 4).unwrap());
        assert_eq!(body, payload);
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (2, &b"next"[..]));
        assert!(!violation.load(Ordering::SeqCst));
    }

    /// A frame written inline that the stream fails is reported once the failure
    /// is published: the session is dead when its sender hears of it.
    #[tokio::test]
    async fn an_inline_write_failure_is_published_before_its_sender_hears_of_it() {
        /// Takes the SYN, then fails every write.
        struct FailAfterSyn {
            written: usize,
        }
        impl AsyncRead for FailAfterSyn {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Pending
            }
        }
        impl AsyncWrite for FailAfterSyn {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                let room = SMP_HEADER_SIZE - self.written;
                if room == 0 {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "peer reset",
                    )));
                }
                let take = room.min(buf.len());
                self.written += take;
                Poll::Ready(Ok(take))
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        impl Stream for FailAfterSyn {
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn delimits_writes(&self) -> bool {
                false
            }
        }

        let mux = SmpMultiplexer::start(Box::new(FailAfterSyn { written: 0 }), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await; // the SYN is written

        let sent = session.send_data(b"lost", None, None).await;
        assert!(
            matches!(&sent, Err(Error::Io(error)) if error.kind() == io::ErrorKind::ConnectionReset),
            "{sent:?}"
        );
        assert!(session.is_dead());
        assert_eq!(mux.data_frame_paths(), (1, 0), "written inline");
    }

    /// A reader writes its session's ACK itself when nothing else writes, sparing
    /// the driver task a turn that would hold the stream while the reader reads.
    #[tokio::test]
    async fn a_reader_writes_its_ack_without_the_driver() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        for seq in 1..=2 {
            write_smp_frame(&mut server_io, SmpHeader::data(0, 1, seq, 4).unwrap(), &[0]).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(session.recv_queue_len(), 2);

        // Two packets retrieved reach the ACK threshold of a 4-packet window.
        for _ in 0..2 {
            session
                .recv_data()
                .now_or_never()
                .unwrap()
                .unwrap()
                .unwrap();
        }
        let mut raw = [0u8; SMP_HEADER_SIZE];
        let read = server_io.read_exact(&mut raw).now_or_never();
        assert!(matches!(read, Some(Ok(_))), "the ACK is on the wire");
        let expected: [u8; SMP_HEADER_SIZE] = [
            0x53, // SMID
            0x02, // FLAGS = ACK
            0x00, 0x00, // SID 0
            0x10, 0x00, 0x00, 0x00, // LENGTH 16
            0x00, 0x00, 0x00, 0x00, // SEQNUM 0: nothing sent
            0x06, 0x00, 0x00, 0x00, // WNDW 4 + 2 retrieved
        ];
        assert_eq!(raw, expected);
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
            fn delimits_writes(&self) -> bool {
                false
            }
        }

        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(WedgeAfterSyn {
                syn_written: 0,
                aborted: Arc::clone(&aborted),
            }),
            INITIAL_SMP_WINDOW,
        );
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

    /// The frame whose deadline aborted a stalled connection reports its own
    /// timeout; every other session reports the connection failing, as ODBC's
    /// 08S01 rather than HYT00.
    #[tokio::test]
    async fn a_stall_abort_fails_other_sessions_as_a_lost_connection() {
        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(WedgeAfter {
                accepted: 0,
                limit: 2 * SMP_HEADER_SIZE,
                aborted: Arc::clone(&aborted),
            }),
            INITIAL_SMP_WINDOW,
        );
        let late = mux.open_session().unwrap();
        let sibling = mux.open_session().unwrap();
        let deadline = Instant::now() + Duration::from_millis(50);
        let res = late.send_data(b"wedged", Some(deadline), None).await;
        assert!(matches!(res, Err(Error::TimeoutError(_))), "{res:?}");
        let sibling_error = sibling.recv_data().await;
        assert!(
            matches!(sibling_error, Err(Error::ConnectionClosed(_))),
            "{sibling_error:?}"
        );
        assert!(aborted.load(Ordering::SeqCst));
    }

    /// Fails every write with `kind`.
    struct FailingWrites {
        kind: io::ErrorKind,
    }

    impl AsyncRead for FailingWrites {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for FailingWrites {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::new(self.kind, "peer reset")))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for FailingWrites {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    /// A stream failure reaches every session as an I/O error of its kind, with
    /// the original error as its source, as on a plain connection.
    #[tokio::test]
    async fn a_stream_failure_keeps_its_kind_and_source_for_every_session() {
        let mux = SmpMultiplexer::start(
            Box::new(FailingWrites {
                kind: io::ErrorKind::ConnectionReset,
            }),
            INITIAL_SMP_WINDOW,
        );
        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        for session in [&s0, &s1] {
            let Err(Error::Io(error)) = session.recv_data().await else {
                panic!("an I/O error");
            };
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
            assert_eq!(error.to_string(), "SMP write failed: peer reset");
            let source = std::error::Error::source(&error).expect("the original error");
            assert_eq!(source.to_string(), "peer reset");
        }
    }

    /// Accepts `limit` bytes, then holds every further write pending forever
    /// without waking: a peer that stopped reading mid-frame.
    struct WedgeAfter {
        accepted: usize,
        limit: usize,
        aborted: Arc<AtomicBool>,
    }

    impl AsyncRead for WedgeAfter {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for WedgeAfter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let room = self.limit - self.accepted;
            if room == 0 {
                return Poll::Pending;
            }
            let take = room.min(buf.len());
            self.accepted += take;
            Poll::Ready(Ok(take))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for WedgeAfter {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn abort(&mut self) {
            self.aborted.store(true, Ordering::SeqCst);
        }
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    /// `abort` reaches a driver blocked mid-frame on a stream that stopped
    /// accepting bytes, even though no deadline arms the stall watchdog.
    #[tokio::test]
    async fn abort_preempts_a_write_wedged_without_a_deadline() {
        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(WedgeAfter {
                accepted: 0,
                limit: SMP_HEADER_SIZE + 10,
                aborted: Arc::clone(&aborted),
            }),
            INITIAL_SMP_WINDOW,
        );
        let session = Arc::new(mux.open_session().unwrap());
        let sender = Arc::clone(&session);
        let send =
            tokio::spawn(async move { sender.send_data(b"wedged mid-frame", None, None).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the frame is wedged after a partial write"
        );

        mux.abort();
        let sent = tokio::time::timeout(Duration::from_secs(1), send)
            .await
            .expect("abort must fail the wedged send")
            .unwrap();
        assert!(matches!(sent, Err(Error::ConnectionClosed(_))));
        assert!(aborted.load(Ordering::SeqCst), "physical stream aborted");
        assert!(matches!(
            session.recv_data().await,
            Err(Error::ConnectionClosed(_))
        ));
        tokio::time::timeout(Duration::from_secs(1), mux.shutdown(true))
            .await
            .expect("shutdown after abort returns at once")
            .unwrap();
    }

    /// Each wait of a send ends at the send's one deadline: for credit, for a frame
    /// queued behind one another send left wedged mid-write, and for its own frame
    /// written inline that the stream took only in part. A frame cut mid-write leaves
    /// no framing to recover, so the stall watchdog then aborts the connection; a
    /// send that fits its deadline is not cut short.
    #[tokio::test(start_paused = true)]
    async fn a_send_ends_at_its_deadline_in_every_wait() {
        const BUDGET: Duration = Duration::from_millis(100);
        for wait in ["credit", "behind a wedged frame", "written in part", "fits"] {
            let aborted = Arc::new(AtomicBool::new(false));
            let (mux, mut server_io) = if matches!(wait, "credit" | "fits") {
                let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
                (mux, Some(server_io))
            } else {
                let wedge = WedgeAfter {
                    accepted: 0,
                    limit: SMP_HEADER_SIZE + 10,
                    aborted: Arc::clone(&aborted),
                };
                (
                    SmpMultiplexer::start(Box::new(wedge), INITIAL_SMP_WINDOW),
                    None,
                )
            };
            let session = Arc::new(mux.open_session().unwrap());
            if let Some(server_io) = server_io.as_mut() {
                let _ = read_smp_frame(server_io).await; // SYN
                for i in 1..=4u8 {
                    session.send_data(&[i; 8], None, None).await.unwrap();
                    let _ = read_smp_frame(server_io).await;
                }
            } else if wait == "behind a wedged frame" {
                session
                    .send_data_with_hook(&[7; 64], None, None, false, false, || {})
                    .await
                    .unwrap();
            }
            // The driver task writes what was queued: the SYN, and the frame it wedges on.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let paths = mux.data_frame_paths();

            let started = Instant::now();
            let send = tokio::spawn({
                let session = Arc::clone(&session);
                async move {
                    session
                        .send_data(&[9; 64], Some(started + BUDGET), None)
                        .await
                }
            });
            if let (Some(server_io), "fits") = (server_io.as_mut(), wait) {
                tokio::time::sleep(BUDGET / 2).await;
                write_smp_frame(server_io, SmpHeader::ack(0, 0, 6), &[]).await;
            }
            let sent = within_10s(send).await.unwrap();
            let elapsed = started.elapsed();
            let outcome = match &sent {
                Ok(()) => "sent",
                Err(Error::TimeoutError(TimeoutErrorType::String(m))) => m.as_str(),
                other => panic!("{wait}: {other:?}"),
            };
            let (expected, after, path, dead) = match wait {
                "credit" => (
                    "Timed out waiting for SMP send window",
                    BUDGET,
                    (0, 0),
                    false,
                ),
                "behind a wedged frame" => (
                    "Timed out waiting for SMP frame write completion",
                    BUDGET,
                    (0, 1),
                    false,
                ),
                "written in part" => (
                    "Timed out waiting for SMP frame write completion",
                    BUDGET,
                    (1, 0),
                    true,
                ),
                _ => ("sent", BUDGET / 2, (1, 0), false),
            };
            assert_eq!(outcome, expected, "{wait}");
            assert!(
                elapsed >= after && elapsed <= after + Duration::from_millis(1),
                "{wait}: {elapsed:?}"
            );
            let (inline, queued) = mux.data_frame_paths();
            assert_eq!(
                (inline - paths.0, queued - paths.1),
                path,
                "{wait}: (inline, queued)"
            );
            if dead {
                // The watchdog fires at the same deadline as the sender's own wait.
                within_10s(async {
                    while !mux.is_dead() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await;
                assert!(
                    started.elapsed() <= BUDGET + Duration::from_millis(1),
                    "{wait}"
                );
            }
            assert_eq!(mux.is_dead(), dead, "{wait}");
            assert_eq!(aborted.load(Ordering::SeqCst), dead, "{wait}");
        }
    }

    /// Delegates to a duplex stream, counting reads that delivered bytes and
    /// handing out at most `max_read` bytes per read.
    struct ChunkedReads {
        inner: DuplexStream,
        max_read: usize,
        reads: Arc<AtomicUsize>,
    }

    impl AsyncRead for ChunkedReads {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let mut chunk = vec![0u8; self.max_read.min(buf.remaining())];
            let mut limited = ReadBuf::new(&mut chunk);
            let polled = Pin::new(&mut self.inner).poll_read(cx, &mut limited);
            if let Poll::Ready(Ok(())) = polled
                && !limited.filled().is_empty()
            {
                self.reads.fetch_add(1, Ordering::SeqCst);
                buf.put_slice(limited.filled());
            }
            polled
        }
    }

    impl AsyncWrite for ChunkedReads {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for ChunkedReads {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    /// Delegates to a duplex stream, recording for each read how many bytes of
    /// the buffer it was passed as initialized and how big the buffer was. With
    /// `zeroes`, it first zeroes the rest (`ReadBuf::initialize_unfilled`), as
    /// `tokio-native-tls` does to read through OpenSSL; without, it initializes
    /// only what it fills, as a socket does.
    struct InitReads {
        inner: DuplexStream,
        zeroes: bool,
        reads: ReadLog,
    }

    type ReadLog = Arc<Mutex<Vec<(usize, usize)>>>;

    impl AsyncRead for InitReads {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let seen = (buf.initialized().len(), buf.capacity());
            self.reads.lock().unwrap().push(seen);
            if !self.zeroes {
                return Pin::new(&mut self.inner).poll_read(cx, buf);
            }
            let (polled, read) = {
                let mut unfilled = ReadBuf::new(buf.initialize_unfilled());
                let polled = Pin::new(&mut self.inner).poll_read(cx, &mut unfilled);
                (polled, unfilled.filled().len())
            };
            if let Poll::Ready(Ok(())) = polled {
                buf.advance(read);
            }
            polled
        }
    }

    impl AsyncWrite for InitReads {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for InitReads {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    fn init_reads_mux(zeroes: bool) -> (Arc<SmpMultiplexer>, DuplexStream, ReadLog) {
        let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
        let reads = ReadLog::default();
        let stream = InitReads {
            inner: client_io,
            zeroes,
            reads: Arc::clone(&reads),
        };
        (
            SmpMultiplexer::start(Box::new(stream), 64),
            server_io,
            reads,
        )
    }

    /// Bytes a zeroing stream zeroed at each read.
    fn zeroed(reads: &ReadLog) -> Vec<usize> {
        let reads = reads.lock().unwrap();
        reads
            .iter()
            .map(|&(initialized, capacity)| capacity - initialized)
            .collect()
    }

    fn data_frame(seq: u32, fill: u8) -> Vec<u8> {
        let mut header = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 100, seq, 4).unwrap().encode(&mut header);
        let mut frame = header.to_vec();
        frame.resize(SMP_HEADER_SIZE + 100, fill);
        frame
    }

    /// The driver task's reads and a session reader's own both pass on the
    /// capacity an earlier read zeroed, so a stream that zeroes what it is not
    /// told is initialized zeroes the read buffer once, not on every read.
    #[tokio::test]
    async fn a_tls_stream_zeroes_the_read_buffer_once() {
        let (mux, mut server_io, reads) = init_reads_mux(true);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        for seq in 1..=16u32 {
            // The driver task reads while no response streams, the reader after.
            session.set_streaming(seq > 8);
            server_io
                .write_all(&data_frame(seq, seq as u8))
                .await
                .unwrap();
            assert_eq!(
                session.recv_data().await.unwrap().unwrap().as_ref(),
                &[seq as u8; 100]
            );
        }

        let zeroed = zeroed(&reads);
        assert!(
            zeroed.len() >= 16,
            "one read per frame at least: {zeroed:?}"
        );
        assert_eq!(
            zeroed.iter().filter(|&&bytes| bytes > 0).count(),
            1,
            "{zeroed:?}"
        );
        assert_eq!(zeroed.iter().sum::<usize>(), SMP_READ_CHUNK_SIZE);
    }

    /// What a read zeroed is trusted only in the allocation it was read into: a
    /// payload its reader still holds pins the read buffer, so the next read goes
    /// into a new allocation, which is zeroed in full.
    #[tokio::test]
    async fn a_new_read_buffer_allocation_is_zeroed_again() {
        let (mux, mut server_io, reads) = init_reads_mux(true);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        session.set_streaming(true);
        server_io.write_all(&data_frame(1, b'a')).await.unwrap();
        let held = session.recv_data().await.unwrap().unwrap();
        let before = reads.lock().unwrap().len();

        server_io.write_all(&data_frame(2, b'b')).await.unwrap();
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            &[b'b'; 100]
        );

        assert_eq!(held.as_ref(), &[b'a'; 100]);
        let zeroed = zeroed(&reads);
        assert_eq!(
            zeroed.get(before),
            Some(&SMP_READ_CHUNK_SIZE),
            "the first read into the new allocation: {zeroed:?}"
        );
        assert_eq!(zeroed[before + 1..].iter().sum::<usize>(), 0, "{zeroed:?}");
    }

    /// A stream that initializes only what it fills, as a socket does, leaves the
    /// rest of the read buffer uninitialized, so no read is told more of it is
    /// initialized.
    #[tokio::test]
    async fn a_stream_initializing_only_what_it_fills_is_not_told_more() {
        let (mux, mut server_io, reads) = init_reads_mux(false);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        for seq in 1..=8u32 {
            session.set_streaming(seq > 4);
            server_io
                .write_all(&data_frame(seq, seq as u8))
                .await
                .unwrap();
            assert_eq!(
                session.recv_data().await.unwrap().unwrap().as_ref(),
                &[seq as u8; 100]
            );
        }

        let reads = reads.lock().unwrap();
        assert!(reads.len() >= 8, "{reads:?}");
        assert!(
            reads.iter().all(|&(initialized, _)| initialized == 0),
            "{reads:?}"
        );
    }

    /// What reads initialized survives only room found in the read buffer's
    /// allocation: a reservation that may allocate forgets it first, since a
    /// reallocation may return memory spanning the old addresses uninitialized.
    #[test]
    fn a_reservation_that_may_allocate_forgets_what_reads_initialized() {
        let (client_io, _server_io) = tokio::io::duplex(64);
        let cell = SmpReadCell::new(Box::new(client_io));
        let mut io = cell.io.lock().unwrap();
        let spare = io.rx.spare_capacity_mut().as_ptr_range();
        let whole = spare.start as usize..spare.end as usize;
        io.rx_initialized = Some(whole.clone());

        reserve_rx(&mut io, 1);
        let kept = io.rx.spare_capacity_mut().as_ptr_range();
        assert_eq!(
            kept.start as usize..kept.end as usize,
            whole,
            "room within the allocation"
        );
        assert_eq!(io.rx_initialized, Some(whole), "room within the allocation");

        // A partial frame stays at the front, so only a larger allocation holds
        // more than the whole buffer.
        io.rx.extend_from_slice(&[0; 100]);
        reserve_rx(&mut io, SMP_READ_CHUNK_SIZE + 1);
        assert_eq!(io.rx_initialized, None);
        assert!(io.rx.capacity() > 100 + SMP_READ_CHUNK_SIZE);
    }

    fn chunked_mux(
        max_read: usize,
        recv_window: u32,
    ) -> (Arc<SmpMultiplexer>, DuplexStream, Arc<AtomicUsize>) {
        let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
        let reads = Arc::new(AtomicUsize::new(0));
        let stream = ChunkedReads {
            inner: client_io,
            max_read,
            reads: Arc::clone(&reads),
        };
        (
            SmpMultiplexer::start(Box::new(stream), recv_window),
            server_io,
            reads,
        )
    }

    /// Frames that arrive together are decoded from one buffered read rather
    /// than one read for each header and another for each payload.
    #[tokio::test]
    async fn frames_arriving_together_need_few_stream_reads() {
        let (mux, mut server_io, reads) = chunked_mux(usize::MAX, 64);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let mut burst = Vec::new();
        for seq in 1..=32u32 {
            let payload = [seq as u8; 100];
            let mut raw = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(0, payload.len(), seq, 4)
                .unwrap()
                .encode(&mut raw);
            burst.extend_from_slice(&raw);
            burst.extend_from_slice(&payload);
        }
        server_io.write_all(&burst).await.unwrap();

        for seq in 1..=32u32 {
            assert_eq!(
                session.recv_data().await.unwrap().unwrap().as_ref(),
                &[seq as u8; 100]
            );
        }
        let reads = reads.load(Ordering::SeqCst);
        assert!(reads <= 4, "{reads} reads for 32 frames sent together");
    }

    /// Headers and payloads split at every byte boundary still reassemble,
    /// including zero-length DATA, a payload larger than one read chunk, an ACK,
    /// and a FIN that ends the session.
    #[tokio::test]
    async fn frames_reassemble_across_arbitrary_read_boundaries() {
        let (mux, mut server_io, _reads) = chunked_mux(7, 64);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        write_smp_frame(&mut server_io, SmpHeader::data(0, 0, 1, 4).unwrap(), &[]).await;
        write_smp_frame(&mut server_io, SmpHeader::data(0, 3, 2, 4).unwrap(), b"abc").await;
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 2, 6), &[]).await;
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, big.len(), 3, 6).unwrap(),
            &big,
        )
        .await;
        write_smp_frame(&mut server_io, SmpHeader::data(0, 1, 4, 6).unwrap(), b"z").await;
        write_smp_frame(&mut server_io, SmpHeader::fin(0, 4, 6), &[]).await;

        assert_eq!(session.recv_data().await.unwrap().unwrap().as_ref(), b"abc");
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            &big[..]
        );
        assert_eq!(session.recv_data().await.unwrap().unwrap().as_ref(), b"z");
        assert!(session.recv_data().await.unwrap().is_none(), "FIN is EOF");
        assert!(!mux.is_dead());
    }

    #[tokio::test]
    async fn oversized_frame_length_fails_the_transport() {
        let (mux, mut server_io, _reads) = chunked_mux(usize::MAX, 4);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 0, 1, 4).unwrap().encode(&mut raw);
        raw[4..8].copy_from_slice(&((MAX_SMP_FRAME_LENGTH + 1) as u32).to_le_bytes());
        server_io.write_all(&raw).await.unwrap();

        assert!(matches!(
            session.recv_data().await,
            Err(Error::ProtocolError(_))
        ));
        assert!(mux.is_dead());
    }

    /// Counts the stream calls coalescing saves: writes that accepted bytes and
    /// flushes. With `delimits`, it stands for a stream whose every write SQL Server
    /// reads on its own (TLS, named pipes).
    struct CountingWrites {
        inner: DuplexStream,
        delimits: bool,
        writes: Arc<AtomicUsize>,
        flushes: Arc<AtomicUsize>,
    }

    impl AsyncRead for CountingWrites {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for CountingWrites {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let polled = Pin::new(&mut self.inner).poll_write(cx, buf);
            if matches!(polled, Poll::Ready(Ok(n)) if n > 0) {
                self.writes.fetch_add(1, Ordering::SeqCst);
            }
            polled
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for CountingWrites {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            self.delimits
        }
    }

    /// Queues one DATA frame on each of four sessions before the driver runs and
    /// returns the `(writes, flushes)` that sent them, after checking the frames
    /// arrived byte-exact and in queue order.
    async fn write_four_queued_frames(delimits: bool) -> (usize, usize) {
        let (client_io, mut server_io) = tokio::io::duplex(1024 * 1024);
        let writes = Arc::new(AtomicUsize::new(0));
        let flushes = Arc::new(AtomicUsize::new(0));
        let stream = CountingWrites {
            inner: client_io,
            delimits,
            writes: Arc::clone(&writes),
            flushes: Arc::clone(&flushes),
        };
        let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
        let sessions: Vec<_> = (0..4).map(|_| mux.open_session().unwrap()).collect();

        // Polled together before the driver first runs, all four sends queue behind
        // their sessions' SYNs, still queued for the driver task.
        let payloads: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i; 100 + usize::from(i)]).collect();
        let sends = sessions
            .iter()
            .zip(&payloads)
            .map(|(session, payload)| session.send_data(payload, None, None));
        for sent in futures::future::join_all(sends).await {
            sent.unwrap();
        }

        for sid in 0..4u16 {
            let (syn, _) = read_smp_frame(&mut server_io).await;
            assert_eq!(syn, SmpHeader::syn(sid, INITIAL_SMP_WINDOW));
        }
        for (sid, payload) in (0u16..).zip(&payloads) {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!(
                hdr,
                SmpHeader::data(sid, payload.len(), 1, INITIAL_SMP_WINDOW).unwrap()
            );
            assert_eq!(&body, payload);
        }
        (
            writes.load(Ordering::SeqCst),
            flushes.load(Ordering::SeqCst),
        )
    }

    /// Frames queued before the driver ran leave in one write and one flush.
    #[tokio::test]
    async fn queued_frames_share_one_write_and_one_flush() {
        assert_eq!(write_four_queued_frames(false).await, (1, 1));
    }

    /// SQL Server closes the connection on a SYN that skips ahead of a lower new
    /// SID (spec-ambiguities.md, MC-SMP 3.3.2.2), so contended opens must reach
    /// the wire in SID order.
    #[tokio::test]
    async fn contended_opens_send_their_syns_in_sid_order() {
        const THREADS: usize = 8;
        const OPENS: usize = 250;
        let (client_io, mut server_io) = tokio::io::duplex(THREADS * OPENS * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let start = std::sync::Barrier::new(THREADS);
        let sessions: Vec<_> = std::thread::scope(|scope| {
            let openers: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        (0..OPENS)
                            .map(|_| mux.open_session().unwrap())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            openers
                .into_iter()
                .flat_map(|opener| opener.join().unwrap())
                .collect()
        });

        for sid in 0..sessions.len() {
            let (syn, _) = read_smp_frame(&mut server_io).await;
            assert_eq!((syn.flags, usize::from(syn.sid)), (SmpFlags::Syn, sid));
        }
    }

    /// SQL Server rejects a TLS record holding part of a frame or more than one
    /// packet's worth of SMP frames, so over TLS every queued frame keeps a write
    /// of its own.
    #[tokio::test]
    async fn tls_streams_never_share_a_write_between_frames() {
        assert_eq!(write_four_queued_frames(true).await, (8, 8));
    }

    /// Graceful shutdown over TLS also writes each session's FIN on its own.
    #[tokio::test]
    async fn tls_shutdown_writes_each_fin_alone() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let writes = Arc::new(AtomicUsize::new(0));
        let stream = CountingWrites {
            inner: client_io,
            delimits: true,
            writes: Arc::clone(&writes),
            flushes: Arc::new(AtomicUsize::new(0)),
        };
        let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
        let _sessions: Vec<_> = (0..3).map(|_| mux.open_session().unwrap()).collect();
        for _ in 0..3 {
            let _ = read_smp_frame(&mut server_io).await; // SYN
        }
        let writes_before = writes.load(Ordering::SeqCst);

        mux.shutdown(true).await.unwrap();

        assert_eq!(writes.load(Ordering::SeqCst) - writes_before, 3);
        let mut fin_sids = Vec::new();
        for _ in 0..3 {
            let (fin, _) = read_smp_frame(&mut server_io).await;
            assert_eq!(fin.flags, SmpFlags::Fin);
            fin_sids.push(fin.sid);
        }
        fin_sids.sort_unstable();
        assert_eq!(fin_sids, [0, 1, 2]);
    }

    /// SQL Server's named pipes are message-type, and it reads each message on its
    /// own, closing the pipe on one holding more than a packet of whole SMP frames
    /// (spec-ambiguities.md, MC-SMP 2.1): over a pipe, as over TLS, every queued
    /// frame and every shutdown FIN is a message of its own. The server end here
    /// reads one message per read, as SQL Server's does. The pipe also runs as
    /// login-only TLS leaves it: TDS 7.4 frames the handshake through a
    /// `TlsOverTdsStream`, which stays around the pipe once TLS ends.
    #[cfg(windows)]
    #[tokio::test]
    async fn named_pipes_never_share_a_message_between_frames() {
        use crate::connection::transport::named_pipes::open_named_pipe_with_retry;
        use crate::connection::transport::ssl_handler::TlsOverTdsStream;
        use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

        for after_login_only_tls in [false, true] {
            let name = format!(
                r"\\.\pipe\mssql-tds-smp-messages-{}-{after_login_only_tls}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .pipe_mode(PipeMode::Message)
                .create(&name)
                .unwrap();
            let pipe: Box<dyn Stream> = Box::new(open_named_pipe_with_retry(&name).await.unwrap());
            let client: Box<dyn Stream> = if after_login_only_tls {
                Box::new(TlsOverTdsStream::new(pipe))
            } else {
                pipe
            };
            server.connect().await.unwrap();
            let mux = SmpMultiplexer::start(client, INITIAL_SMP_WINDOW);
            let sessions: Vec<_> = (0..4).map(|_| mux.open_session().unwrap()).collect();
            // Polled together before the driver first runs, all four sends queue
            // behind their sessions' SYNs, as in `write_four_queued_frames`.
            let payloads: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i; 100 + usize::from(i)]).collect();
            let sends = sessions
                .iter()
                .zip(&payloads)
                .map(|(session, payload)| session.send_data(payload, None, None));
            for sent in futures::future::join_all(sends).await {
                sent.unwrap();
            }
            assert_eq!(mux.data_frame_paths(), (0, 4), "queued, not written inline");
            mux.shutdown(true).await.unwrap();

            let mut frames = Vec::new();
            let mut message = vec![0u8; 64 * 1024];
            loop {
                let len = match server.read(&mut message).await {
                    Ok(0) => break,
                    Ok(len) => len,
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
                    Err(error) => panic!("{error}"),
                };
                assert!(len >= SMP_HEADER_SIZE, "a message of {len} bytes");
                let header =
                    SmpHeader::decode(message[..SMP_HEADER_SIZE].try_into().unwrap()).unwrap();
                assert_eq!(
                    header.length as usize, len,
                    "one whole frame per message (after login-only TLS: {after_login_only_tls}), \
                     not {header:?} and more"
                );
                frames.push((header.flags, header.sid));
            }
            let (mut fins, opened): (Vec<_>, Vec<_>) = frames
                .into_iter()
                .partition(|(flags, _)| *flags == SmpFlags::Fin);
            assert_eq!(
                opened,
                [SmpFlags::Syn, SmpFlags::Data]
                    .into_iter()
                    .flat_map(|flags| (0..4).map(move |sid| (flags, sid)))
                    .collect::<Vec<_>>()
            );
            fins.sort_unstable_by_key(|&(_, sid)| sid);
            assert_eq!(
                fins,
                (0..4).map(|sid| (SmpFlags::Fin, sid)).collect::<Vec<_>>()
            );
        }
    }

    /// A queued frame's payload: its length and bytes differ from the frames
    /// around it, so a buffer kept with a previous frame's bytes corrupts it.
    fn queued_payload(sid: u16, seq: u32) -> Vec<u8> {
        let len = 40 + (usize::from(sid) * 97 + seq as usize * 61) % 300;
        vec![(sid as u8).wrapping_mul(16).wrapping_add(seq as u8); len]
    }

    fn counting_stream(client_io: DuplexStream, delimits: bool) -> CountingWrites {
        CountingWrites {
            inner: client_io,
            delimits,
            writes: Arc::new(AtomicUsize::new(0)),
            flushes: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Waits until the `ACK` granting `session` the peer's window up to `window`
    /// was dispatched, rather than for a time that may end before it.
    async fn wait_for_peer_window(session: &SmpSession, window: u32) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.peer_window() != window {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the ACK is dispatched");
    }

    /// A frame queued after the one before it was written fills that frame's
    /// buffer, so a long message allocates one: over a stream that delimits its
    /// writes (TLS, named pipes), where each frame is written alone from its
    /// sender's buffer. The buffer grows only to the largest frame it carries,
    /// whatever the previous frame left in it, so it is kept at that size.
    #[tokio::test]
    async fn queued_frames_fill_the_buffer_of_a_written_frame() {
        const FRAMES: u32 = 32;
        let (client_io, mut server_io) = tokio::io::duplex(1024 * 1024);
        let mux = SmpMultiplexer::start(
            Box::new(counting_stream(client_io, true)),
            INITIAL_SMP_WINDOW,
        );
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, FRAMES), &[]).await;
        wait_for_peer_window(&s, FRAMES).await;

        let reader = tokio::spawn(async move {
            for seq in 1..=FRAMES {
                let (hdr, body) = read_smp_frame(&mut server_io).await;
                assert_eq!((hdr.sid, hdr.seqnum), (0, seq));
                assert_eq!(body, queued_payload(0, seq));
            }
        });
        for seq in 1..=FRAMES {
            s.send_data_with_hook(&queued_payload(0, seq), None, None, true, false, || {})
                .await
                .unwrap();
        }
        reader.await.unwrap();
        assert_eq!(
            mux.data_frame_paths(),
            (0, FRAMES as usize),
            "(inline, queued)"
        );
        assert_eq!(mux.frame_buffers(), (1, 1), "(allocated, kept)");
        let largest = (1..=FRAMES)
            .map(|seq| SMP_HEADER_SIZE + queued_payload(0, seq).len())
            .max();
        assert_eq!(mux.kept_frame_capacities(), Vec::from_iter(largest));
    }

    /// Frames coalesced into one write hand their buffers back too, and the
    /// connection keeps at most 4 of them: here 16 frames queued
    /// before the driver task runs, then 4 more that need no allocation.
    #[tokio::test]
    async fn coalesced_frames_hand_back_their_buffers_up_to_the_spare_limit() {
        let (client_io, mut server_io) = tokio::io::duplex(1024 * 1024);
        let mux = SmpMultiplexer::start(
            Box::new(counting_stream(client_io, false)),
            INITIAL_SMP_WINDOW,
        );
        let sessions: Vec<_> = (0..4).map(|_| mux.open_session().unwrap()).collect();
        for seq in 1..=4 {
            for (sid, session) in (0u16..).zip(&sessions) {
                queue_data(session, &queued_payload(sid, seq))
                    .now_or_never()
                    .expect("within the window and the quota")
                    .unwrap();
            }
        }
        for sid in 0..4u16 {
            let (syn, _) = read_smp_frame(&mut server_io).await;
            assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sid));
        }
        for seq in 1..=4 {
            for sid in 0..4u16 {
                let (hdr, body) = read_smp_frame(&mut server_io).await;
                assert_eq!((hdr.sid, hdr.seqnum), (sid, seq));
                assert_eq!(body, queued_payload(sid, seq));
            }
        }
        assert_eq!(mux.frame_buffers(), (16, 4), "(allocated, kept)");

        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 8), &[]).await;
        wait_for_peer_window(&sessions[0], 8).await;
        for seq in 5..=8 {
            queue_data(&sessions[0], &queued_payload(0, seq))
                .now_or_never()
                .expect("within the window and the quota")
                .unwrap();
        }
        for seq in 5..=8 {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!((hdr.sid, hdr.seqnum), (0, seq));
            assert_eq!(body, queued_payload(0, seq));
        }
        assert_eq!(mux.frame_buffers(), (16, 4), "(allocated, kept)");
    }

    /// A coalesced batch is retried byte for byte across partial and pending
    /// writes, and is never flushed while a write is pending.
    #[tokio::test]
    async fn coalesced_batch_never_flushes_during_a_pending_write() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let violation = Arc::new(AtomicBool::new(false));
        let mock = StrictSchannelMockStream {
            inner: client_io,
            max_chunk: 7,
            pending_every: 2,
            write_calls: 0,
            write_in_progress: false,
            flush_during_pending_write: Arc::clone(&violation),
        };
        let mux = SmpMultiplexer::start(Box::new(mock), INITIAL_SMP_WINDOW);
        let sessions: Vec<_> = (0..3).map(|_| mux.open_session().unwrap()).collect();
        let payloads: Vec<Vec<u8>> = (0..3u8).map(|i| vec![b'a' + i; 20]).collect();
        let sends = sessions
            .iter()
            .zip(&payloads)
            .map(|(session, payload)| session.send_data(payload, None, None));
        for sent in futures::future::join_all(sends).await {
            sent.unwrap();
        }

        for sid in 0..3u16 {
            let (syn, _) = read_smp_frame(&mut server_io).await;
            assert_eq!(syn, SmpHeader::syn(sid, INITIAL_SMP_WINDOW));
        }
        for (sid, payload) in (0u16..).zip(&payloads) {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!(
                hdr,
                SmpHeader::data(sid, payload.len(), 1, INITIAL_SMP_WINDOW).unwrap()
            );
            assert_eq!(&body, payload);
        }
        assert!(!violation.load(Ordering::SeqCst));
    }

    /// A backlog of commands that write nothing still hands the poll back to
    /// reads and the stall watchdog after the per-poll budget.
    #[tokio::test]
    async fn command_backlog_yields_after_the_per_poll_budget() {
        let (client_io, _server_io) = tokio::io::duplex(1024);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(client_io), Arc::new(SmpShared::new()), cmd_rx);
        // Nothing has been received yet, so every ACK is elided at stamp time.
        let entry = Arc::new(SmpSessionEntry::new(
            0,
            INITIAL_SMP_WINDOW.into(),
            Arc::new(SmpRecvGrowthPool::new(0)),
        ));
        for _ in 0..3 * MAX_FRAMES_PER_POLL {
            cmd_tx
                .send(SmpDriverCmd::Ack {
                    entry: Arc::clone(&entry),
                })
                .unwrap();
        }
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let cell = Arc::clone(&driver.cell);
        let mut io = cell
            .lock_for_driver()
            .expect("nobody else holds the stream");
        assert!(matches!(
            driver.poll_writes(&mut cx, &mut io),
            LoopStep::BudgetReached
        ));
        assert_eq!(driver.cmd_rx.len(), 2 * MAX_FRAMES_PER_POLL);
    }

    /// Frames that arrived together hand the poll back to writes and the stall
    /// watchdog after the per-poll budget, as a command backlog does, whatever
    /// they carry: data, nothing (`MC-SMP 2.2.5` allows a `DATA` LENGTH of 16),
    /// or only credit.
    #[tokio::test]
    async fn arrived_frames_yield_after_the_per_poll_budget() {
        const BACKLOG: usize = 3 * MAX_FRAMES_PER_POLL;
        for (kind, payload_len) in [("DATA", 1), ("empty DATA", 0), ("ACK", 0)] {
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let shared = Arc::new(SmpShared::new());
            let mut driver = SmpDriver::new(Box::new(client_io), Arc::clone(&shared), cmd_rx);
            let entry = Arc::new(SmpSessionEntry::new(
                0,
                (BACKLOG as u32).into(),
                Arc::new(SmpRecvGrowthPool::new(0)),
            ));
            shared
                .sessions
                .lock()
                .unwrap()
                .entries
                .insert(0, Arc::clone(&entry));
            for seq in 1..=BACKLOG as u32 {
                let header = if kind == "ACK" {
                    SmpHeader::ack(0, 0, INITIAL_SMP_WINDOW)
                } else {
                    SmpHeader::data(0, payload_len, seq, INITIAL_SMP_WINDOW).unwrap()
                };
                write_smp_frame(&mut server_io, header, &[seq as u8][..payload_len]).await;
            }
            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            let cell = Arc::clone(&driver.cell);
            let mut io = cell
                .lock_for_driver()
                .expect("nobody else holds the stream");
            assert!(
                matches!(driver.poll_reads(&mut cx, &mut io), LoopStep::BudgetReached),
                "{kind}"
            );
            let queued = if kind == "ACK" {
                0
            } else {
                MAX_FRAMES_PER_POLL
            };
            assert_eq!(
                entry.core.lock().unwrap().recv_queue.len(),
                queued,
                "{kind}"
            );
            assert_eq!(
                io.rx.len(),
                (BACKLOG - MAX_FRAMES_PER_POLL) * (SMP_HEADER_SIZE + payload_len),
                "{kind}: the frames past the budget are left unread"
            );
        }
    }

    /// Counts the wakes of a future polled by hand.
    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl std::task::Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl WakeCount {
        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// Sends `count` empty `DATA` frames on session 0, from `SEQNUM` `first` on.
    async fn write_empty_frames(server_io: &mut DuplexStream, first: u32, count: u32) {
        for seq in first..first + count {
            write_smp_frame(server_io, SmpHeader::data(0, 0, seq, 4).unwrap(), &[]).await;
        }
    }

    /// Waits until the driver task has queued `len` packets for `session`.
    async fn wait_queued(session: &SmpSession, len: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.recv_queue_len() < len {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the driver task queues the frames");
    }

    /// A reader skips a queued burst of empty `DATA` frames a budget per poll,
    /// waking itself to skip more, so a peer sending them cannot hold its thread.
    /// Each skipped frame still counts as a retrieved packet (`MC-SMP 3.1.4.2`),
    /// acknowledged a quarter of the window at a time as data is
    /// (`MC-SMP 3.1.5.2.3`).
    #[tokio::test]
    async fn a_burst_of_queued_empty_frames_is_skipped_a_budget_per_poll() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), 64);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        write_empty_frames(&mut server_io, 1, 64).await;
        wait_queued(&session, 64).await;

        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut cx = Context::from_waker(&waker);
        let mut polls = Vec::new();
        for _ in 0..8 {
            assert!(session.poll_recv_data(&mut cx, true).is_pending());
            polls.push((session.recv_queue_len(), wakes.count()));
        }
        // The last poll finds nothing left and waits instead of waking itself.
        assert_eq!(
            polls,
            [
                (56, 1),
                (48, 2),
                (40, 3),
                (32, 4),
                (24, 5),
                (16, 6),
                (8, 7),
                (0, 7)
            ],
            "(queued, wakes) after each poll"
        );
        let mut acked = Vec::new();
        for _ in 0..4 {
            let (header, _) = read_smp_frame(&mut server_io).await;
            assert_eq!(header.flags, SmpFlags::Ack);
            acked.push(header.wndw);
        }
        assert_eq!(acked, [80, 96, 112, 128]);

        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 65, 4).unwrap(),
            b"tail",
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while wakes.count() < 8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the waiting reader is woken");
        match session.poll_recv_data(&mut cx, true) {
            Poll::Ready(Ok(Some(payload))) => assert_eq!(payload.as_ref(), b"tail"),
            other => panic!("{other:?}"),
        }
    }

    /// A payload queued behind a whole budget of empty `DATA` frames is returned
    /// by the poll that skips them: the budget bounds the frames skipped, not data.
    #[tokio::test]
    async fn a_payload_behind_a_budget_of_empty_frames_is_returned_in_the_same_poll() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), 16);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        let budget = MAX_INLINE_FRAMES as u32;
        write_empty_frames(&mut server_io, 1, budget).await;
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, budget + 1, 4).unwrap(),
            b"data",
        )
        .await;
        wait_queued(&session, MAX_INLINE_FRAMES + 1).await;

        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut cx = Context::from_waker(&waker);
        match session.poll_recv_data(&mut cx, true) {
            Poll::Ready(Ok(Some(payload))) => assert_eq!(payload.as_ref(), b"data"),
            other => panic!("{other:?}"),
        }
        assert!(session.poll_recv_data(&mut cx, true).is_pending());
        assert_eq!(wakes.count(), 0, "with nothing queued, it waits");
    }

    /// The session's end queued behind empty `DATA` frames, the peer's `FIN` or
    /// the transport's failure, is reported only once the reader has skipped
    /// them, still a budget per poll.
    #[tokio::test]
    async fn the_session_end_behind_queued_empty_frames_is_reported_after_them() {
        for fin in [true, false] {
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), 64);
            let session = mux.open_session().unwrap();
            let _ = read_smp_frame(&mut server_io).await; // SYN
            write_empty_frames(&mut server_io, 1, 24).await;
            if fin {
                write_smp_frame(&mut server_io, SmpHeader::fin(0, 24, 4), &[]).await;
            }
            wait_queued(&session, 24).await;
            if !fin {
                drop(server_io);
            }
            let entry = mux.shared.get_session(0).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !mux.is_dead()
                    && entry.core.lock().unwrap().state != SmpSessionState::FinReceived
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the session ends");

            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut cx = Context::from_waker(&waker);
            let mut polls = Vec::new();
            let ended = loop {
                match session.poll_recv_data(&mut cx, true) {
                    Poll::Pending => polls.push((session.recv_queue_len(), wakes.count())),
                    Poll::Ready(result) => break result,
                }
                assert!(polls.len() <= 24, "fin: {fin}: the reader makes progress");
            };
            if fin {
                assert!(matches!(ended, Ok(None)), "{ended:?}");
            } else {
                assert!(
                    matches!(&ended, Err(Error::ConnectionClosed(m))
                        if m == "Connection closed by server while reading SMP header"),
                    "{ended:?}"
                );
            }
            assert_eq!(
                polls,
                [(16, 1), (8, 2)],
                "fin: {fin}: (queued, wakes) after each poll"
            );
        }
    }

    /// A reader's budget spans the empty `DATA` payloads it skips in its queue and
    /// the frames it reads inline while a response streams: with one unit left
    /// after skipping, it reads one more empty frame inline and yields, the data
    /// behind it left for its next poll.
    #[tokio::test]
    async fn the_budget_spans_queued_empty_frames_and_frames_read_inline() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), 16);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        let queued = MAX_INLINE_FRAMES as u32 - 1;
        write_empty_frames(&mut server_io, 1, queued).await;
        wait_queued(&session, queued as usize).await;
        // While a response streams, the driver task reads only for a waiting reader.
        session.set_streaming(true);
        write_empty_frames(&mut server_io, queued + 1, 1).await;
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, queued + 2, 4).unwrap(),
            b"data",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            session.recv_queue_len(),
            queued as usize,
            "left on the stream"
        );

        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut cx = Context::from_waker(&waker);
        assert!(session.poll_recv_data(&mut cx, true).is_pending());
        assert_eq!(
            (session.recv_queue_len(), wakes.count()),
            (1, 1),
            "the empty frame read inline is left queued, and the reader woke itself"
        );
        assert!(
            !mux.shared.has_read_waiters(),
            "a reader yielding on its budget does not count as waiting"
        );
        match session.poll_recv_data(&mut cx, true) {
            Poll::Ready(Ok(Some(payload))) => assert_eq!(payload.as_ref(), b"data"),
            other => panic!("{other:?}"),
        }
    }

    /// Queues one DATA frame for the driver task, without an inline write or a
    /// completion waiter: it completes once the frame holds its send reservation,
    /// which it keeps until the task commits the frame.
    fn queue_data<'a>(
        session: &'a SmpSession,
        payload: &'a [u8],
    ) -> impl Future<Output = TdsResult<bool>> + 'a {
        session.send_data_with_hook(payload, None, None, false, false, || {})
    }

    /// A sender blocked only on the full local quota wakes once the driver commits
    /// one of the queued frames; nothing else would wake it here. The quota is
    /// filled with queued frames before the driver task runs, and the blocked
    /// sender is awaited alone: polled again, it only waits on its `Notified`
    /// again, so only the driver's wakeup completes it.
    #[tokio::test]
    async fn sender_blocked_on_the_local_quota_wakes_when_a_frame_is_committed() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        // The peer's window is not the limit.
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 100), &[]).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        for seq in 1..=MAX_LOCAL_INFLIGHT_SENDS_PER_SID {
            queue_data(&s, &[seq as u8])
                .now_or_never()
                .expect("within the quota")
                .unwrap();
        }
        let count = MAX_LOCAL_INFLIGHT_SENDS_PER_SID + 1;
        let last = [count as u8];
        let blocked = queue_data(&s, &last);
        tokio::pin!(blocked);
        assert!(
            blocked.as_mut().now_or_never().is_none(),
            "the sender over the quota waits"
        );
        let waited_for_peer = tokio::time::timeout(Duration::from_secs(5), blocked)
            .await
            .expect("the driver's commit of a queued frame wakes the sender over the quota")
            .unwrap();
        assert!(
            !waited_for_peer,
            "a wait for the local quota is not one for the peer's credit"
        );
        for seq in 1..=count {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!((hdr.seqnum, body), (seq, vec![seq as u8]));
        }
        assert_eq!(
            mux.data_frame_paths(),
            (0, count as usize),
            "(inline, queued)"
        );
    }

    /// The local quota, not the peer's window, bounds the frames a session has
    /// queued for the driver task: with WNDW = 100 the fifth queued frame waits,
    /// and frames keep flowing past the initial window once the task commits them.
    #[tokio::test]
    async fn local_send_quota_bounds_large_peer_wndw() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Peer advertises WNDW = 100.
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 100), &[]).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Queued before the driver task runs, so each frame keeps its reservation.
        assert_eq!(MAX_LOCAL_INFLIGHT_SENDS_PER_SID, 4);
        for seq in 1..=MAX_LOCAL_INFLIGHT_SENDS_PER_SID {
            queue_data(&s, &[seq as u8; 4])
                .now_or_never()
                .expect("within the quota")
                .unwrap();
        }
        assert!(
            queue_data(&s, &[5; 4]).now_or_never().is_none(),
            "the peer's window admits a fifth frame; the local quota does not"
        );
        for seq in 1..=MAX_LOCAL_INFLIGHT_SENDS_PER_SID {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!((hdr.seqnum, body), (seq, vec![seq as u8; 4]));
        }

        let reader_task = tokio::spawn(async move {
            for seq in 5..=20u32 {
                let (hdr, body) = read_smp_frame(&mut server_io).await;
                assert_eq!(hdr.seqnum, seq);
                assert_eq!(body, vec![seq as u8; 4]);
            }
        });
        for seq in 5..=20u32 {
            s.send_data_with_hook(&[seq as u8; 4], None, None, true, false, || {})
                .await
                .unwrap();
        }
        reader_task.await.unwrap();
        assert_eq!(mux.data_frame_paths(), (0, 20), "(inline, queued)");
    }

    /// On a `current_thread` runtime the driver task leaves the thread to other
    /// tasks after `MAX_FRAMES_PER_POLL` frames in each direction, and wakes itself
    /// to finish a backlog nothing else would wake it for: here three polls' worth
    /// of queued `SYN`s and of `DATA` that arrived together.
    #[tokio::test]
    async fn current_thread_read_write_fairness() {
        const BACKLOG: usize = 3 * MAX_FRAMES_PER_POLL;
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), BACKLOG as u32);
        let sessions: Vec<_> = (0..BACKLOG).map(|_| mux.open_session().unwrap()).collect();
        for seq in 1..=BACKLOG as u32 {
            write_smp_frame(
                &mut server_io,
                SmpHeader::data(0, 1, seq, INITIAL_SMP_WINDOW).unwrap(),
                &[seq as u8],
            )
            .await;
        }

        // Wakes itself after each look, as the driver task does, so the two take
        // turns on the thread.
        let shared = Arc::clone(&mux.shared);
        let observer = tokio::spawn(async move {
            let mut seen = Vec::new();
            loop {
                let syns = shared
                    .all_sessions()
                    .iter()
                    .filter(|entry| entry.core.lock().unwrap().syn_stamped)
                    .count();
                let data = shared
                    .get_session(0)
                    .unwrap()
                    .core
                    .lock()
                    .unwrap()
                    .recv_queue
                    .len();
                seen.push((syns, data));
                if (syns, data) == (BACKLOG, BACKLOG) {
                    return seen;
                }
                let mut woken = false;
                std::future::poll_fn(|cx| {
                    if woken {
                        Poll::Ready(())
                    } else {
                        woken = true;
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                })
                .await;
            }
        });
        let seen = tokio::time::timeout(Duration::from_secs(5), observer)
            .await
            .expect("the driver task finishes its backlog without another wakeup")
            .unwrap();
        assert!(
            seen.iter().any(|&(syns, _)| 0 < syns && syns < BACKLOG),
            "writes yield within the backlog: {seen:?}"
        );
        assert!(
            seen.iter().any(|&(_, data)| 0 < data && data < BACKLOG),
            "reads yield within the backlog: {seen:?}"
        );
        drop(sessions);
    }

    /// A session's queued sends and its reads share the driver task on a
    /// `current_thread` runtime while the peer opens the window two packets at a
    /// time: the task writes each frame as credit arrives and reads the echoes
    /// meanwhile.
    #[tokio::test]
    async fn queued_sends_and_reads_interleave_on_a_current_thread_runtime() {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = Arc::new(mux.open_session().unwrap());
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Echo server that feeds inbound packets while it reads outbound ones,
        // granting send credit two packets at a time.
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
                s_tx.send_data_with_hook(&i.to_le_bytes(), None, None, true, false, || {})
                    .await
                    .unwrap();
            }
        });

        for i in 1..=24u32 {
            let got = s.recv_data().await.unwrap().unwrap();
            assert_eq!(got.as_ref(), &i.to_le_bytes());
        }
        sender.await.unwrap();
        server.await.unwrap();
        assert_eq!(mux.data_frame_paths(), (0, 24), "(inline, queued)");
    }

    #[tokio::test]
    async fn shutdown_closes_all_sessions_and_try_recv_data_skips_empty() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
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

    /// A session the server closed has ended only once every packet sent before
    /// its FIN was taken: a payload still queued is not certified read.
    #[tokio::test]
    async fn a_session_ends_by_its_peer_only_once_its_queue_is_read() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 1, 4).unwrap(),
            b"tail",
        )
        .await;
        write_smp_frame(&mut server_io, SmpHeader::fin(0, 1, 4), &[]).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while s0.state() != crate::connection::transport::smp::SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        assert!(!s0.ended_by_peer());
        assert_eq!(s0.try_recv_data().unwrap().unwrap().as_ref(), b"tail");
        assert!(s0.ended_by_peer());
    }

    /// A sender whose driver task ends between its liveness check and queueing
    /// its frame, as a task on another thread can, finds the queue closed with
    /// the frame's credit reserved. It gives the credit back and reports the
    /// connection's failure, without the credit's guard locking the session the
    /// sender holds, which would deadlock it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abort_and_enqueue_failure_rolls_back_without_deadlock() {
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        let ended = Arc::new(AtomicBool::new(false));
        let (ending, flag) = (Arc::clone(&mux), Arc::clone(&ended));
        mux.shared.set_before_data_queued(move || {
            ending.abort();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !ending.cmd_tx.is_closed() {
                assert!(std::time::Instant::now() < deadline, "the driver task ends");
                std::thread::sleep(Duration::from_millis(1));
            }
            flag.store(true, Ordering::SeqCst);
        });

        // Sent from a plain thread, so a deadlock fails the wait below.
        let (sent_tx, sent_rx) = oneshot::channel();
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _ = sent_tx.send(runtime.block_on(queue_data(&session, b"too late")));
        });
        let sent = tokio::time::timeout(Duration::from_secs(10), sent_rx)
            .await
            .expect("the failed enqueue returns instead of deadlocking")
            .expect("the sender finished");

        assert!(
            ended.load(Ordering::SeqCst),
            "the queue closed after the reservation"
        );
        assert!(
            matches!(&sent, Err(Error::ConnectionClosed(m)) if m == "SMP transport connection aborted"),
            "{sent:?}"
        );
        let entry = mux.shared.get_session(0).unwrap();
        assert_eq!(
            entry.core.lock().unwrap().reserved_sends,
            0,
            "the credit is given back"
        );
        assert!(
            !mux.shared.has_queued_cmds(),
            "the failed queueing is not counted"
        );
        assert_eq!(mux.data_frame_paths(), (0, 0));
    }

    /// A send right after `abort` fails with the abort's error before it reserves
    /// credit: the inline write and the queue both check liveness first.
    #[tokio::test]
    async fn a_send_after_abort_fails_before_reserving_credit() {
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        let reserved = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&reserved);
        mux.shared
            .set_before_data_queued(move || flag.store(true, Ordering::SeqCst));
        mux.abort();

        let sent = s.send_data(b"after-abort", None, None).await;
        assert!(
            matches!(&sent, Err(Error::ConnectionClosed(m)) if m == "SMP transport connection aborted"),
            "{sent:?}"
        );
        assert!(!reserved.load(Ordering::SeqCst), "no credit was reserved");
        assert_eq!(
            mux.data_frame_paths(),
            (0, 0),
            "nothing was written or queued"
        );
    }

    /// A send on a session the peer closed fails at once: out of `Established`,
    /// the session can reserve no credit, so a sender waiting for one would hang.
    #[tokio::test]
    async fn a_send_on_a_session_the_peer_closed_fails_at_once() {
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        write_smp_frame(&mut server_io, SmpHeader::fin(0, 0, 4), &[]).await;
        assert!(
            s.recv_data().await.unwrap().is_none(),
            "the peer's FIN arrived"
        );

        let sent = tokio::time::timeout(Duration::from_secs(5), s.send_data(b"late", None, None))
            .await
            .expect("fails instead of waiting for credit");
        assert!(
            matches!(&sent, Err(Error::ConnectionClosed(m)) if m == "SMP session 0 is closing or closed"),
            "{sent:?}"
        );
        assert_eq!(mux.data_frame_paths(), (0, 0));
    }

    /// While a response streams, the driver leaves packets nobody waits for on the
    /// stream, so their arrival wakes no thread, and the reader reads them itself.
    #[tokio::test]
    async fn a_streamed_response_is_read_only_when_its_reader_asks() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        session.set_streaming(true);
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 1, 4).unwrap(),
            b"pkt1",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            session.recv_queue_len(),
            0,
            "nobody waits, so nothing is read"
        );

        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt1"
        );
        assert!(!mux.shared.has_read_waiters());
    }

    /// A reader that waits on a streamed response before its next packet arrives
    /// is served by the driver, which then stops reading.
    #[tokio::test]
    async fn a_reader_waiting_on_a_streamed_response_is_served_by_the_driver() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = Arc::new(mux.open_session().unwrap());
        let _ = read_smp_frame(&mut server_io).await; // SYN
        session.set_streaming(true);
        let reader = tokio::spawn({
            let session = Arc::clone(&session);
            async move { session.recv_data().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!reader.is_finished());
        assert!(mux.shared.has_read_waiters());

        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 1, 4).unwrap(),
            b"pkt1",
        )
        .await;
        let got = tokio::time::timeout(Duration::from_secs(2), reader)
            .await
            .expect("the driver reads for a waiting reader")
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(got.as_ref(), b"pkt1");
        assert!(!mux.shared.has_read_waiters());

        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 2, 4).unwrap(),
            b"pkt2",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            session.recv_queue_len(),
            0,
            "a served reader stops the reads"
        );
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt2"
        );
    }

    /// A reader that finds its own frame read together with another session's
    /// dispatches both before releasing the stream: that other session may be
    /// waiting with nobody left to read for it.
    #[tokio::test]
    async fn an_inline_read_dispatches_every_buffered_frame() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let a = mux.open_session().unwrap();
        let b = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1
        a.set_streaming(true);
        let mut both = Vec::new();
        for (sid, payload) in [(0u16, b"for a"), (1, b"for b")] {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, payload.len(), 1, 4)
                .unwrap()
                .encode(&mut raw);
            both.extend_from_slice(&raw);
            both.extend_from_slice(payload);
        }
        // One write, so one stream read returns both frames.
        server_io.write_all(&both).await.unwrap();

        assert_eq!(a.recv_data().await.unwrap().unwrap().as_ref(), b"for a");
        assert_eq!(b.recv_queue_len(), 1);
        assert_eq!(b.try_recv_data().unwrap().unwrap().as_ref(), b"for b");
    }

    /// A reader takes its own payloads straight out of the read buffer, where the
    /// wire put them, rather than through its arena, and reads into the same
    /// allocation again once it has dropped them; another session's payload, which
    /// may wait, still goes through that session's arena.
    #[tokio::test]
    async fn an_inline_reader_takes_its_own_payloads_out_of_the_read_buffer() {
        const LEN: usize = 4000;
        let frame = |sid: u16, seq: u32, fill: u8| {
            let mut header = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, LEN, seq, 4)
                .unwrap()
                .encode(&mut header);
            let mut frame = header.to_vec();
            frame.resize(SMP_HEADER_SIZE + LEN, fill);
            frame
        };
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let a = mux.open_session().unwrap();
        let b = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1
        a.set_streaming(true);
        let start = mux.read_cell().unwrap().unread_at();
        // One write, so one stream read returns every frame.
        let frames = [frame(0, 1, b'a'), frame(1, 1, b'b'), frame(0, 2, b'c')].concat();
        server_io.write_all(&frames).await.unwrap();

        let first = a.recv_data().await.unwrap().unwrap();
        let second = a.recv_data().await.unwrap().unwrap();
        assert_eq!(first.as_ref(), &[b'a'; LEN]);
        assert_eq!(second.as_ref(), &[b'c'; LEN]);
        assert_eq!(first.as_ptr(), start.wrapping_add(SMP_HEADER_SIZE));
        assert_eq!(
            second.as_ptr(),
            start.wrapping_add(3 * SMP_HEADER_SIZE + 2 * LEN)
        );
        assert_eq!(a.recv_arena_capacity(), 0);
        assert!(b.recv_arena_capacity() >= LEN);
        assert_eq!(b.try_recv_data().unwrap().unwrap().as_ref(), &[b'b'; LEN]);

        drop((first, second));
        server_io.write_all(&frame(0, 3, b'd')).await.unwrap();
        let third = a.recv_data().await.unwrap().unwrap();
        assert_eq!(third.as_ref(), &[b'd'; LEN]);
        assert_eq!(third.as_ptr(), start.wrapping_add(SMP_HEADER_SIZE));
    }

    /// A sender waiting for send credit counts as a reader, so the ACK granting it
    /// is read while a response streams and nobody else reads.
    #[tokio::test]
    async fn a_sender_waiting_for_credit_reads_its_ack_while_a_response_streams() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = Arc::new(mux.open_session().unwrap());
        let _ = read_smp_frame(&mut server_io).await; // SYN
        session.set_streaming(true);
        for i in 1..=4u32 {
            session.send_data(&[i as u8; 8], None, None).await.unwrap();
            let _ = read_smp_frame(&mut server_io).await;
        }
        let blocked = tokio::spawn({
            let session = Arc::clone(&session);
            async move { session.send_data(b"fifth", None, None).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked.is_finished());
        assert!(mux.shared.has_read_waiters());

        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await;
        tokio::time::timeout(Duration::from_secs(2), blocked)
            .await
            .expect("the ACK is read for the waiting sender")
            .unwrap()
            .unwrap();
        let (hdr, body) = read_smp_frame(&mut server_io).await;
        assert_eq!((hdr.seqnum, body.as_slice()), (5, &b"fifth"[..]));
        assert!(!mux.shared.has_read_waiters());
    }

    /// Awaits `fut`, failing the test if it is still pending after 10 s, virtual
    /// time included.
    async fn within_10s<F: Future>(fut: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(10), fut)
            .await
            .expect("finishes within 10 s")
    }

    /// Waits until a session reader or a sender waiting for credit counts as
    /// reading, as one that waits does.
    async fn wait_for_read_demand(mux: &SmpMultiplexer) {
        within_10s(async {
            while !mux.shared.has_read_waiters() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }

    /// After a waiter is gone, a streamed response's next packet, which nobody
    /// waits for, is left on the stream until its reader asks for it, then read.
    async fn assert_read_only_when_asked(
        streaming: &SmpSession,
        server_io: &mut DuplexStream,
        seq: u32,
        exit: impl std::fmt::Debug,
    ) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let sid = streaming.sid();
        write_smp_frame(server_io, SmpHeader::data(sid, 4, seq, 4).unwrap(), b"next").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(streaming.recv_queue_len(), 0, "{exit:?}: read unasked");
        let next = within_10s(streaming.recv_data()).await.unwrap().unwrap();
        assert_eq!(next.as_ref(), b"next", "{exit:?}");
    }

    /// However a send waiting for credit ends, it stops counting as a reader:
    /// otherwise the driver task reads on for it, and a streamed response's next
    /// packet is read with nobody asking for it.
    #[tokio::test(start_paused = true)]
    async fn a_credit_wait_stops_counting_as_a_reader_on_every_exit() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Exit {
            Credit,
            PeerFin,
            Closed,
            Cancelled,
            PastDeadline,
            Dropped,
            ConnectionLost,
        }
        for exit in [
            Exit::Credit,
            Exit::PeerFin,
            Exit::Closed,
            Exit::Cancelled,
            Exit::PastDeadline,
            Exit::Dropped,
            Exit::ConnectionLost,
        ] {
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let sender = Arc::new(mux.open_session().unwrap());
            let streaming = mux.open_session().unwrap();
            let _ = read_smp_frame(&mut server_io).await; // SYN 0
            let _ = read_smp_frame(&mut server_io).await; // SYN 1
            streaming.set_streaming(true);
            for i in 1..=4u32 {
                sender.send_data(&[i as u8; 8], None, None).await.unwrap();
                let _ = read_smp_frame(&mut server_io).await;
            }
            let cancel = CancelHandle::new();
            let deadline = Instant::now() + Duration::from_millis(100);
            let blocked = tokio::spawn({
                let sender = Arc::clone(&sender);
                let child = cancel.child_handle();
                async move {
                    let deadline = (exit == Exit::PastDeadline).then_some(deadline);
                    sender.send_data(b"fifth", deadline, Some(&child)).await
                }
            });
            wait_for_read_demand(&mux).await;

            match exit {
                Exit::Credit => write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await,
                Exit::PeerFin => {
                    write_smp_frame(&mut server_io, SmpHeader::fin(0, 0, 4), &[]).await
                }
                Exit::Closed => drop(sender.enqueue_fin()),
                Exit::Cancelled => cancel.cancel(),
                Exit::PastDeadline => {}
                Exit::Dropped => blocked.abort(),
                Exit::ConnectionLost => mux.abort(),
            }
            let sent = within_10s(blocked).await;
            let outcome = match &sent {
                Ok(Ok(())) => "sent".to_string(),
                Ok(Err(Error::ConnectionClosed(m))) => format!("closed: {m}"),
                Ok(Err(Error::OperationCancelledError(m))) => format!("cancelled: {m}"),
                Ok(Err(Error::TimeoutError(TimeoutErrorType::String(m)))) => {
                    format!("timed out: {m}")
                }
                Err(join) if join.is_cancelled() => "dropped".to_string(),
                other => panic!("{exit:?}: {other:?}"),
            };
            let expected = match exit {
                Exit::Credit => "sent",
                Exit::PeerFin | Exit::Closed => "closed: SMP session 0 is closing or closed",
                Exit::Cancelled => "cancelled: SMP send cancelled while waiting for send window",
                Exit::PastDeadline => "timed out: Timed out waiting for SMP send window",
                Exit::Dropped => "dropped",
                Exit::ConnectionLost => "closed: SMP transport connection aborted",
            };
            assert_eq!(outcome, expected, "{exit:?}");
            if exit == Exit::PastDeadline {
                assert_eq!(Instant::now(), deadline, "the wait ends at its deadline");
            }
            assert!(!mux.shared.has_read_waiters(), "{exit:?}");
            if exit != Exit::ConnectionLost {
                assert_read_only_when_asked(&streaming, &mut server_io, 1, exit).await;
            }
        }
    }

    /// However a session reader's wait ends, it stops counting as a reader: as its
    /// data or its session's end is queued for it, before it even runs; as it finds
    /// the connection failed; or once the read is abandoned (what `SmpReadWait`
    /// does) or the session dropped. The driver task would otherwise read on for a
    /// reader that is gone.
    #[tokio::test(start_paused = true)]
    async fn a_reader_wait_stops_counting_on_every_exit() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Exit {
            Data,
            PeerFin,
            ConnectionLost,
            Abandoned,
            SessionDropped,
        }
        for exit in [
            Exit::Data,
            Exit::PeerFin,
            Exit::ConnectionLost,
            Exit::Abandoned,
            Exit::SessionDropped,
        ] {
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let mut reader = Some(mux.open_session().unwrap());
            let streaming = mux.open_session().unwrap();
            let _ = read_smp_frame(&mut server_io).await; // SYN 0
            let _ = read_smp_frame(&mut server_io).await; // SYN 1
            streaming.set_streaming(true);
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut cx = Context::from_waker(&waker);
            let poll = |reader: &SmpSession, cx: &mut Context<'_>| reader.poll_recv_data(cx, true);
            assert!(poll(reader.as_ref().unwrap(), &mut cx).is_pending());
            assert!(mux.shared.has_read_waiters(), "{exit:?}: the reader waits");

            match exit {
                Exit::Data => {
                    write_smp_frame(
                        &mut server_io,
                        SmpHeader::data(0, 4, 1, 4).unwrap(),
                        b"data",
                    )
                    .await
                }
                Exit::PeerFin => {
                    write_smp_frame(&mut server_io, SmpHeader::fin(0, 0, 4), &[]).await
                }
                Exit::ConnectionLost => mux.abort(),
                Exit::Abandoned => reader.as_ref().unwrap().end_read_wait(),
                Exit::SessionDropped => drop(reader.take()),
            }
            if matches!(exit, Exit::Data | Exit::PeerFin | Exit::ConnectionLost) {
                within_10s(async {
                    while wakes.count() == 0 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await;
                assert_eq!(
                    mux.shared.has_read_waiters(),
                    exit == Exit::ConnectionLost,
                    "{exit:?}: ended as it was queued, before the reader ran"
                );
                let ended = match poll(reader.as_ref().unwrap(), &mut cx) {
                    Poll::Ready(Ok(Some(data))) => format!("data: {:?}", data.as_ref()),
                    Poll::Ready(Ok(None)) => "end".to_string(),
                    Poll::Ready(Err(Error::ConnectionClosed(m))) => format!("closed: {m}"),
                    other => panic!("{exit:?}: {other:?}"),
                };
                let expected = match exit {
                    Exit::Data => "data: [100, 97, 116, 97]",
                    Exit::PeerFin => "end",
                    _ => "closed: SMP transport connection aborted",
                };
                assert_eq!(ended, expected, "{exit:?}");
            }
            assert!(!mux.shared.has_read_waiters(), "{exit:?}");
            if exit != Exit::ConnectionLost {
                assert_read_only_when_asked(&streaming, &mut server_io, 1, exit).await;
            }
        }
    }

    /// An end of stream a reader finds while a response streams fails every
    /// session, and runs the failure hook once, as one the driver finds does.
    #[tokio::test]
    async fn an_end_of_stream_read_inline_fails_every_session_once() {
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let hook_fired = Arc::new(AtomicUsize::new(0));
        let hook_clone = Arc::clone(&hook_fired);
        mux.set_on_physical_failure(move |_| {
            hook_clone.fetch_add(1, Ordering::SeqCst);
        });
        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1
        s0.set_streaming(true);
        drop(server_io);

        // The reader finds the end of stream on its first poll, before the driver
        // task runs, and leaves the failure for the task to publish.
        let first = s0.recv_data();
        tokio::pin!(first);
        assert!(futures::poll!(&mut first).is_pending());
        let cell = mux.read_cell().expect("the driver task has not run");
        assert!(
            cell.io.lock().unwrap().fatal.is_some(),
            "found by the reader"
        );
        drop(cell);

        let errors = [
            tokio::time::timeout(Duration::from_secs(2), first).await,
            tokio::time::timeout(Duration::from_secs(2), s1.recv_data()).await,
        ];
        for error in errors {
            let error = error.expect("the failure reaches every session");
            assert!(
                matches!(&error, Err(Error::ConnectionClosed(m))
                    if m == "Connection closed by server while reading SMP header"),
                "{error:?}"
            );
        }
        assert!(mux.is_dead());
        assert_eq!(hook_fired.load(Ordering::SeqCst), 1);
    }

    /// The end of the last streamed response catches up with what arrived on the
    /// reader's thread, so a FIN sent right after its last packet is seen at
    /// once, as the eager driver would have seen it.
    #[tokio::test]
    async fn the_end_of_a_streamed_response_dispatches_a_fin_sent_after_it() {
        use crate::connection::transport::smp::SmpSessionState;
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        session.set_streaming(true);
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 1, 4).unwrap(),
            b"last",
        )
        .await;
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"last"
        );
        write_smp_frame(&mut server_io, SmpHeader::fin(0, 1, 4), &[]).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(session.state(), SmpSessionState::Established);

        session.set_streaming(false);
        assert_eq!(
            session.state(),
            SmpSessionState::FinReceived,
            "the reader catches up itself"
        );
        assert!(!mux.shared.arrivals_unseen());
    }

    /// A session dropped while its response streams leaves the catch-up to the
    /// driver task, whose next pass does it, so new requests stop reading first.
    #[tokio::test]
    async fn the_driver_catches_up_once_the_last_streamed_response_ends() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        assert!(!mux.shared.arrivals_unseen());
        session.set_streaming(true);
        drop(session);
        assert!(mux.shared.idle_catch_up_pending());

        tokio::time::timeout(Duration::from_secs(2), async {
            while mux.shared.arrivals_unseen() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the driver task catches up");
    }

    /// Frames that keep arriving hold a catch-up only until a pass drains the
    /// stream, here once they pause: what arrived before it is then all seen.
    #[tokio::test]
    async fn catching_up_ends_once_arriving_frames_pause() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let streaming = mux.open_session().unwrap();
        let _sibling = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1
        streaming.set_streaming(true);
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::ack(1, 0, 4).encode(&mut raw);
        let batch = raw.repeat(64);
        let stop = Arc::new(AtomicBool::new(false));
        let flood = tokio::spawn({
            let stop = Arc::clone(&stop);
            async move {
                while !stop.load(Ordering::SeqCst) {
                    server_io.write_all(&batch).await.unwrap();
                }
                server_io
            }
        });
        // The flood fills the stream before the catch-up starts.
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Dropped mid-stream: the catch-up is left to whoever reads next.
        drop(streaming);
        assert!(mux.shared.idle_catch_up_pending());

        let catch_up = tokio::spawn({
            let mux = Arc::clone(&mux);
            async move { mux.see_arrived().await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.store(true, Ordering::SeqCst);
        let _server_io = flood.await.unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(5), catch_up)
            .await
            .expect("catching up ends")
            .unwrap();
        assert!(seen);
        assert!(!mux.shared.idle_catch_up_pending());
        assert!(
            !mux.shared.has_read_waiters(),
            "a catch-up that ended stops counting as a reader"
        );
    }

    /// However many frames arrived before an end of stream, a catch-up reads on
    /// to it: none is recorded before the failure, which the next request must
    /// find published to recover the idle connection.
    #[tokio::test]
    async fn a_catch_up_reads_on_to_an_end_of_stream_behind_many_frames() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let streaming = mux.open_session().unwrap();
        let _sibling = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1
        streaming.set_streaming(true);
        drop(streaming);
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::ack(1, 0, 4).encode(&mut raw);
        server_io.write_all(&raw.repeat(4000)).await.unwrap();
        drop(server_io);
        assert!(mux.shared.idle_catch_up_pending());

        let seen = tokio::time::timeout(Duration::from_secs(5), mux.see_arrived())
            .await
            .expect("catching up ends");
        assert!(!seen, "the end of stream stops it");
        assert!(mux.is_dead());
        assert!(mux.shared.idle_catch_up_pending(), "nothing was recorded");
    }

    /// A connection that dies while someone holds the stream ends every catch-up
    /// at once, waiting or starting after: no pass will record one, and the holder
    /// cannot tell them.
    #[tokio::test]
    async fn a_catch_up_ends_when_the_connection_dies_with_the_stream_held() {
        let (client_io, _server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        mux.shared.end_stream();
        let cell = mux.read_cell().unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _held = cell.io.lock().unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let waiting = tokio::spawn({
            let mux = Arc::clone(&mux);
            async move { mux.see_arrived().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());

        mux.abort();
        let after = tokio::time::timeout(Duration::from_secs(2), mux.see_arrived())
            .await
            .expect("a catch-up starting after the failure ends");
        let before = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("the waiting catch-up ends")
            .unwrap();
        assert_eq!((before, after), (false, false));
        assert!(!mux.shared.has_read_waiters(), "neither counts as a reader");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    /// A stream held by someone else is no evidence of what arrived, even with no
    /// session left to read for: the catch-up waits for a pass that drains it.
    #[tokio::test]
    async fn a_busy_stream_never_counts_as_caught_up() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        mux.shared.end_stream();
        // Held on another thread, as a session reader there holds it.
        let cell = mux.read_cell().unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _held = cell.io.lock().unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        drop(server_io);

        let catch_up = tokio::spawn({
            let mux = Arc::clone(&mux);
            async move { mux.see_arrived().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!catch_up.is_finished(), "nothing was read");

        release_tx.send(()).unwrap();
        holder.join().unwrap();
        mux.shared.wake_driver();
        let seen = tokio::time::timeout(Duration::from_secs(2), catch_up)
            .await
            .expect("the driver task reads the end of stream")
            .unwrap();
        assert!(!seen);
        assert!(mux.is_dead());
    }

    /// An inline reader dispatches at most its budget of frames, its own among
    /// them, and wakes the driver task for those it leaves buffered: nothing
    /// else would, as no read is registered on the stream.
    #[tokio::test]
    async fn an_inline_read_leaves_frames_past_its_budget_to_the_driver() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let sessions: Vec<_> = (0..4).map(|_| mux.open_session().unwrap()).collect();
        for _ in 0..4 {
            let _ = read_smp_frame(&mut server_io).await; // SYN
        }
        sessions[0].set_streaming(true);
        // Consumes the read the driver registered while it read eagerly; parked
        // without demand, it registers none.
        write_smp_frame(&mut server_io, SmpHeader::data(1, 1, 1, 4).unwrap(), &[1]).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(sessions[1].recv_queue_len(), 0);

        // With the frame above, 13 frames wait on the stream, the reader's second.
        let mut frames = Vec::new();
        let mut push = |sid: u16, seq: u32| {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, 1, seq, 4).unwrap().encode(&mut raw);
            frames.extend_from_slice(&raw);
            frames.push(sid as u8);
        };
        push(0, 1);
        (2..=4).for_each(|seq| push(1, seq));
        for sid in [2, 3] {
            (1..=4).for_each(|seq| push(sid, seq));
        }
        server_io.write_all(&frames).await.unwrap();

        assert_eq!(MAX_INLINE_FRAMES, 8);
        assert_eq!(
            sessions[0].recv_data().await.unwrap().unwrap().as_ref(),
            [0]
        );
        let queued = || {
            sessions[1..]
                .iter()
                .map(|session| session.recv_queue_len())
                .collect::<Vec<_>>()
        };
        assert_eq!(queued(), [4, 3, 0], "8 frames dispatched inline");
        tokio::time::timeout(Duration::from_secs(2), async {
            while queued() != [4, 4, 4] {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the driver task dispatches the frames left buffered");
    }

    /// Nine one-byte `DATA` frames on the stream of a connection streaming a
    /// response to session 0, with no read registered for them: four each for
    /// sessions 1 and 2, which one stream read returns, then one for session 0.
    async fn a_budget_of_frames_before_the_readers_own() -> (
        Arc<SmpMultiplexer>,
        Vec<SmpSession>,
        DuplexStream,
        Arc<AtomicUsize>,
    ) {
        assert_eq!(MAX_INLINE_FRAMES, 8);
        let (mux, mut server_io, reads) = chunked_mux(
            MAX_INLINE_FRAMES * (SMP_HEADER_SIZE + 1),
            INITIAL_SMP_WINDOW,
        );
        let sessions: Vec<_> = (0..3).map(|_| mux.open_session().unwrap()).collect();
        for _ in 0..3 {
            let _ = read_smp_frame(&mut server_io).await; // SYN
        }
        sessions[0].set_streaming(true);
        // Consumes the read the driver registered while it read eagerly; parked
        // without demand, it registers none.
        write_smp_frame(&mut server_io, SmpHeader::data(1, 1, 1, 4).unwrap(), &[1]).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut frames = Vec::new();
        let mut push = |sid: u16, seq: u32| {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, 1, seq, 4).unwrap().encode(&mut raw);
            frames.extend_from_slice(&raw);
            frames.push(sid as u8);
        };
        (2..=4).for_each(|seq| push(1, seq));
        (1..=4).for_each(|seq| push(2, seq));
        push(0, 1);
        server_io.write_all(&frames).await.unwrap();
        assert_eq!(
            (queue_lens(&sessions), reads.load(Ordering::SeqCst)),
            (vec![0, 0, 0], 0),
            "left on the stream"
        );
        (mux, sessions, server_io, reads)
    }

    fn queue_lens(sessions: &[SmpSession]) -> Vec<usize> {
        sessions.iter().map(SmpSession::recv_queue_len).collect()
    }

    /// A reader whose inline read spends its budget on other sessions' frames
    /// just as its read buffer empties yields without reading the stream again,
    /// and wakes itself: with no frame left buffered for the driver task and no
    /// read registered on the stream, nothing else would wake it for its own.
    #[tokio::test]
    async fn an_inline_reader_out_of_budget_as_its_buffer_empties_wakes_itself() {
        let (_mux, sessions, _server_io, reads) = a_budget_of_frames_before_the_readers_own().await;
        let state = || (queue_lens(&sessions), reads.load(Ordering::SeqCst));
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut cx = Context::from_waker(&waker);
        assert!(sessions[0].poll_recv_data(&mut cx, true).is_pending());
        assert_eq!(
            (state(), wakes.count()),
            ((vec![0, 4, 4], 1), 1),
            "one stream read, its 8 frames dispatched, and the reader woke itself"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            (state(), wakes.count()),
            ((vec![0, 4, 4], 1), 1),
            "nothing else reads the reader's frame or wakes it"
        );
        match sessions[0].poll_recv_data(&mut cx, true) {
            Poll::Ready(Ok(Some(payload))) => assert_eq!(payload.as_ref(), [0]),
            other => panic!("{other:?}"),
        }
        assert_eq!(state(), (vec![0, 4, 4], 2));
    }

    /// The catch-up as the last response stops streaming, spending its budget just
    /// as its read buffer empties, wakes the driver task for the rest of the
    /// stream: nothing else would.
    #[tokio::test]
    async fn a_catch_up_out_of_budget_as_its_buffer_empties_wakes_the_driver() {
        let (_mux, sessions, _server_io, reads) = a_budget_of_frames_before_the_readers_own().await;
        sessions[0].set_streaming(false);
        assert_eq!(
            (queue_lens(&sessions), reads.load(Ordering::SeqCst)),
            (vec![0, 4, 4], 1),
            "the catch-up read the budget's 8 frames"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while sessions[0].recv_queue_len() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the driver task reads the frame the catch-up left on the stream");
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    /// A driver task dropped before it ended, as its runtime shut down, fails
    /// the sessions waiting on it, a reader relying on it to read included.
    #[tokio::test]
    async fn a_dropped_driver_task_fails_its_waiting_readers() {
        let driver_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = {
            let _entered = driver_runtime.enter();
            SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW)
        };
        let session = Arc::new(mux.open_session().unwrap());
        let _ = read_smp_frame(&mut server_io).await; // SYN
        session.set_streaming(true);
        let reader = tokio::spawn({
            let session = Arc::clone(&session);
            async move { session.recv_data().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!reader.is_finished());

        driver_runtime.shutdown_background();
        let read = tokio::time::timeout(Duration::from_secs(2), reader)
            .await
            .expect("the dropped task fails its waiting reader")
            .unwrap();
        assert!(
            matches!(&read, Err(Error::ConnectionClosed(msg)) if msg == "SMP driver task stopped"),
            "{read:?}"
        );
        assert!(mux.is_dead());
    }

    /// The stream closes when the driver task ends, though the multiplexer and its
    /// sessions, which session readers reach it through, live on.
    #[tokio::test]
    async fn the_stream_closes_when_the_driver_ends() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        mux.abort();
        let mut buf = [0u8; SMP_HEADER_SIZE];
        let read = tokio::time::timeout(Duration::from_secs(2), server_io.read(&mut buf))
            .await
            .expect("the driver's end closes the stream")
            .unwrap();
        assert_eq!(read, 0);
        assert!(session.is_dead());
    }
}
