// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `[MC-SMP]` transport state, atomic packet sends, and session settlement for
//! [`NetworkTransport`].

use std::future::poll_fn;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::time::Instant;
use tracing::{debug, warn};

use crate::connection::bulk_copy_state::ATTENTION_TIMEOUT_SECONDS;
use crate::connection::transport::network_transport::{
    AttentionSettlement, NetworkTransport, SharedStream, Stream,
};
use crate::connection::transport::smp::shared::TrackedSendHandle;
use crate::connection::transport::smp::{SendOptions, SmpSession, SmpSessionState};
use crate::core::{EncryptionSetting, NegotiatedEncryptionSetting, TdsResult};
use crate::error::Error::TimeoutError;
use crate::error::TimeoutErrorType;
use crate::io::packet_writer::PacketWriter;
use crate::message::messages::{PacketStatusFlags, PacketType, ResetConnectionMode};
use crate::token::data_classification::DataClassificationVersion;
use crate::token::tokens::{DoneStatus, TokenType, Tokens};

/// Out-of-band handle for transmitting TDS `ATTENTION` while a parser future
/// holds `&mut NetworkTransport`.
#[derive(Clone)]
pub(super) enum AttentionSender {
    Direct(SharedStream),
    Smp(Arc<SmpSession>),
}

/// Heap-boxed SMP per-session transport state, so `TransportIo` stays two words
/// (one more than a bare `SharedStream`) instead of growing by this struct.
pub(super) struct SmpTransportIo {
    pub(super) session: Arc<SmpSession>,
    /// Unread tail of an SMP `DATA` payload that did not fit in the
    /// remaining space of `tds_read_buffer.working_buffer`.
    pub(super) pending: bytes::Bytes,
    pub(super) pending_offset: usize,
    /// Pre-stamp flag of `self.pending`, captured under `entry.core` lock at
    /// dequeue time (`reserved_sends > 0`).
    pending_pre_stamp: bool,
    /// Pre-stamp flag of the most recent `poll_read` copy into `working_buffer`.
    last_read_pre_stamp: bool,
    /// True if any byte of the TDS packet currently being assembled in
    /// `working_buffer` came from a pre-stamp SMP `DATA` chunk.
    working_pre_stamp: bool,
    /// True if any packet of the current (not-yet-EOM) TDS message came from a
    /// pre-stamp SMP `DATA` chunk.
    message_pre_stamp: bool,
    /// True if the most recently framed TDS packet whose tokens are being
    /// parsed belonged to a pre-stamp message.
    framed_pre_stamp: bool,
    /// Optional hook fired outside all SMP locks once a TDS packet carrying
    /// `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN` is committed to `SmpDriver`,
    /// until `set_on_reset_enqueued` clears it. Receives `Some(handle)` for
    /// queued frames so callers can distinguish confirmed zero-byte stamp/FIN
    /// refusal (`handle.was_refused()`) from pending or stamped frames (`None`
    /// when written inline).
    on_reset_enqueued: Option<Arc<dyn Fn(Option<TrackedSendHandle>) + Send + Sync>>,
    /// Carrier dispatch gate (`CARRIER_OPEN -> CARRIER_DISPATCHED` + leaf
    /// `TrackedSendHandle` slot) shared with [`ResetCarrierGuard`] and claimed
    /// mechanically under `entry.core` before stamping or queuing a reset frame.
    reset_dispatch_gate:
        Option<Arc<crate::connection::transport::smp::shared::CarrierDispatchGate>>,
    /// Shared per-checkout MARS carrier disposition updated when a pre-enqueue
    /// request start is rejected due to unread/queued inbound `DATA`.
    carrier_disposition: Option<Arc<crate::connection::mars::MarsClientDisposition>>,
    /// Pre-commit snapshot for the most recent queued SMP request start, so
    /// MARS teardown/settlement can roll back that start's own obligations if
    /// its send future was dropped and `SmpDriver` later refused it with zero
    /// wire bytes written. Kept in boxed `SmpTransportIo` to avoid growing
    /// `NetworkTransport`.
    refused_start_rollback: Option<RefusedStartRollback>,
    /// True once a request start on a previously inactive transport was
    /// confirmed refused without writing wire bytes (awaited or reconciled
    /// after future drop).
    refused_start_clean: bool,
    /// Continuous per-session incremental fatal scanner (`DONE_SRVERROR` at EOM
    /// and self-delimiting message-prefix class-20+ `ERROR` tokens) fed every
    /// non-empty chunk dequeued by [`Self::poll_read`] from byte 0 of the
    /// session (zero heap allocations or locks: parses 8-byte TDS headers,
    /// keeps a 13-byte rolling EOM tail, and walks non-row prefix tokens until
    /// `COLMETADATA`/`ROW` disables prefix scanning until the next `EOM`).
    /// Re-armed at proven token and wire-row-end boundaries via
    /// [`NetworkTransport::rearm_smp_fatal_scanner_at_token_boundary`] so
    /// post-`COLMETADATA` / post-row / late post-`ATTENTION` / 1-byte-progress
    /// dropped `ERROR(>=20)` tokens are caught seamlessly with zero double-feeding.
    /// Unverified reset carriers also mirror chunks into `carrier_disposition`
    /// so reverse-order `ResetCarrierGuard::drop` can scan without owning
    /// `&NetworkTransport`. Reset only when caching a verified clean idle session.
    inbound_fatal_scanner: UnframedTdsServerErrorScanner,
    /// Cumulative TDS payload bytes framed into `tds_read_buffer` on this
    /// session since the last `reset_inbound_fatal_scanner()`, keeping
    /// `parser_pos = delivered_payload_bytes - unread` invariant under
    /// `working_buffer` compaction and across coalesced multi-packet frames.
    pub(super) delivered_payload_bytes: u64,
    /// Smallest column index from which zero wire payload bytes remain for the
    /// currently positioned row (`None` when outside a row or already re-armed),
    /// computed once per row on SMP so every subsequent column exit is O(1).
    active_row_wire_end_col: Option<usize>,
    #[cfg(test)]
    rearm_scan_bytes_for_test: usize,
    #[cfg(test)]
    wire_end_bitmap_scans_for_test: usize,
    /// Packets of the current response framed so far without `EOM`.
    unended_packets: u32,
}

/// Packets a response runs to before it counts as streamed and the connection
/// reads it on demand ([`SmpSession::set_streaming_with_budget`]). A shorter
/// one the driver task reads eagerly, decrypting and dispatching it in parallel
/// with its reader at the cost of at most this many wakes; a longer one would
/// wake the task, on SQL Server's CPU over loopback, for nearly every packet.
pub(super) const STREAMED_RESPONSE_PACKETS: u32 = 16;

impl SmpTransportIo {
    /// Counts the current response's packets as they are framed
    /// (`MS-TDS 2.2.3.1.2`); see [`STREAMED_RESPONSE_PACKETS`]. Any catch-up
    /// triggered when EOM ends the last streaming session draws from the
    /// caller's remaining `budget` (deferring to the driver task when spent).
    ///
    /// Returns whether the framed TDS packet belonged to a pre-stamp inbound
    /// message (bytes dequeued while an outbound `DATA` frame was still queued
    /// unstamped in `SmpDriver`), preserving that classification for token
    /// parsing (`framed_pre_stamp`) and across coalesced `pending_bytes`
    /// (`has_extra_bytes`).
    #[inline(never)]
    pub(super) fn note_packet_framed(
        &mut self,
        end_of_message: bool,
        has_extra_bytes: bool,
        budget: &mut usize,
    ) -> bool {
        let packet_pre_stamp = self.working_pre_stamp;
        self.message_pre_stamp |= packet_pre_stamp;
        let response_pre_stamp = self.message_pre_stamp;
        self.framed_pre_stamp = response_pre_stamp;
        self.working_pre_stamp = if has_extra_bytes {
            self.last_read_pre_stamp
        } else {
            false
        };
        if end_of_message {
            self.message_pre_stamp = false;
            self.unended_packets = 0;
            self.session.set_streaming_with_budget(false, budget);
        } else {
            self.unended_packets = self.unended_packets.saturating_add(1);
            if self.unended_packets == STREAMED_RESPONSE_PACKETS {
                self.session.set_streaming_with_budget(true, budget);
            }
        }
        response_pre_stamp
    }

    /// Resets unframed pre-stamp flags when the reader buffer is reset; keeps
    /// `message_pre_stamp` until EOM or `ATTENTION` acknowledgement (so a
    /// re-entry between two packets of a stale reply cannot lose classification)
    /// and preserves `working_pre_stamp` when unframed `pending_bytes` remain
    /// in `tds_read_buffer`. `framed_pre_stamp` is overwritten on the next
    /// `note_packet_framed` (matching `TdsTransport::reset_reader`).
    pub(super) fn clear_pre_stamp_on_reset(&mut self, has_pending_bytes: bool) {
        let Self {
            session: _,
            pending: _,
            pending_offset: _,
            pending_pre_stamp: _,
            last_read_pre_stamp,
            working_pre_stamp,
            message_pre_stamp: _,
            framed_pre_stamp: _,
            on_reset_enqueued: _,
            reset_dispatch_gate: _,
            carrier_disposition: _,
            refused_start_rollback: _,
            refused_start_clean: _,
            inbound_fatal_scanner: _,
            delivered_payload_bytes: _,
            active_row_wire_end_col,
            #[cfg(test)]
                rearm_scan_bytes_for_test: _,
            #[cfg(test)]
                wire_end_bitmap_scans_for_test: _,
            unended_packets: _,
        } = self;
        *active_row_wire_end_col = None;
        if !has_pending_bytes {
            *working_pre_stamp = false;
            *last_read_pre_stamp = false;
        }
    }

    /// Clears message- and framed-level pre-stamp flags once an `ATTENTION`
    /// acknowledgement ends the cancelled message.
    pub(super) fn clear_pre_stamp_on_attention_ack(&mut self) {
        let Self {
            session: _,
            pending: _,
            pending_offset: _,
            pending_pre_stamp: _,
            last_read_pre_stamp: _,
            working_pre_stamp: _,
            message_pre_stamp,
            framed_pre_stamp,
            on_reset_enqueued: _,
            reset_dispatch_gate: _,
            carrier_disposition: _,
            refused_start_rollback: _,
            refused_start_clean: _,
            inbound_fatal_scanner: _,
            delivered_payload_bytes: _,
            active_row_wire_end_col: _,
            #[cfg(test)]
                rearm_scan_bytes_for_test: _,
            #[cfg(test)]
                wire_end_bitmap_scans_for_test: _,
            unended_packets: _,
        } = self;
        *message_pre_stamp = false;
        *framed_pre_stamp = false;
    }

    /// Copies received payload bytes into `dst`, which is not empty, keeping
    /// the part of a `DATA` payload that does not fit for the next read;
    /// `Ready(Ok(0))` once the peer's `FIN` ended the session. Without `wait`
    /// (a synchronous probe) nothing is registered for `Pending`. `budget` is
    /// shared across session reads within one outer poll.
    #[inline(never)]
    pub(super) fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        dst: &mut [u8],
        wait: bool,
        budget: &mut usize,
    ) -> Poll<TdsResult<usize>> {
        if self.pending_offset == self.pending.len() {
            match self.session.poll_recv_chunk_with_budget(cx, wait, budget) {
                Poll::Ready(Ok(Some(chunk))) => {
                    if !chunk.payload.is_empty() {
                        #[cfg(test)]
                        if let Some(disp) = self.carrier_disposition.as_ref() {
                            disp.maybe_pause_before_mirror_for_test();
                        }
                        self.inbound_fatal_scanner.feed(&chunk.payload);
                        if let Some(disp) = self.carrier_disposition.as_ref() {
                            disp.feed_inbound_chunk(&chunk.payload, chunk.recv_epoch);
                        }
                    }
                    self.pending = chunk.payload;
                    self.pending_offset = 0;
                    self.pending_pre_stamp = chunk.pre_stamp;
                }
                Poll::Ready(Ok(None)) => return Poll::Ready(Ok(0)),
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        } else if wait {
            match tokio::task::coop::poll_proceed(cx) {
                Poll::Ready(coop) => coop.made_progress(),
                Poll::Pending => return Poll::Pending,
            }
        }
        let take = (self.pending.len() - self.pending_offset).min(dst.len());
        dst[..take].copy_from_slice(&self.pending[self.pending_offset..self.pending_offset + take]);
        self.last_read_pre_stamp = self.pending_pre_stamp;
        self.working_pre_stamp |= self.pending_pre_stamp;
        self.pending_offset += take;
        if self.pending_offset == self.pending.len() {
            self.pending = bytes::Bytes::new();
            self.pending_offset = 0;
            self.pending_pre_stamp = false;
        }
        Poll::Ready(Ok(take))
    }
}

/// Ends a session reader's wait when the read that waited is dropped, so a
/// cancelled read, or a lookahead past its deadline, leaves no read demand
/// behind (see `SmpSession::poll_recv_chunk_with_budget`). Armed by the first
/// `Pending`.
#[derive(Default)]
pub(super) struct SmpReadWait(Option<Arc<SmpSession>>);

impl SmpReadWait {
    pub(super) fn arm(&mut self, session: &Arc<SmpSession>) {
        if self.0.is_none() {
            self.0 = Some(Arc::clone(session));
        }
    }
}

impl Drop for SmpReadWait {
    fn drop(&mut self) {
        #[cold]
        #[inline(never)]
        fn release(session: Arc<SmpSession>) {
            session.end_read_wait();
        }
        if let Some(session) = self.0.take() {
            release(session);
        }
    }
}

/// Backing I/O for [`NetworkTransport`]: either a direct physical stream or a
/// multiplexed `[MC-SMP]` session.
pub(super) enum TransportIo {
    Direct(SharedStream),
    Smp(Box<SmpTransportIo>),
}

/// Immutable per-connection transport metadata needed to build a fresh
/// [`NetworkTransport`] around a new or cached [`SmpSession`].
// Dark-launched for upcoming W1-3+ MARS connection slices (#953).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct SmpTransportTemplate {
    pub(crate) encryption: Option<NegotiatedEncryptionSetting>,
    pub(crate) packet_size: u32,
    pub(crate) server_spid: u16,
    pub(crate) encryption_setting: EncryptionSetting,
    pub(crate) use_tds74_tls_wrapping: bool,
    pub(crate) column_encryption_supported: bool,
    pub(crate) data_classification_version: Option<DataClassificationVersion>,
}

/// Parsed fields of an outbound TDS packet header needed when recording an
/// `[MC-SMP]` send commit.
#[derive(Clone, Copy)]
struct CommittedPacket {
    packet_type: u8,
    packet_id: u8,
    is_eom: bool,
    is_ignored: bool,
    carries_reset: bool,
}

impl CommittedPacket {
    fn from_bytes(data: &[u8]) -> Self {
        let status = data.get(1).copied().unwrap_or(0);
        Self {
            packet_type: data.first().copied().unwrap_or_default(),
            packet_id: data.get(6).copied().unwrap_or_default(),
            is_eom: status & PacketStatusFlags::Eom as u8 != 0,
            is_ignored: status & PacketStatusFlags::Ignore as u8 != 0,
            carries_reset: (status
                & (PacketStatusFlags::ResetConnection as u8
                    | PacketStatusFlags::ResetConnectionSkipTran as u8))
                != 0,
        }
    }
}

/// Pre-commit transport snapshot for a queued `[MC-SMP]` request start whose
/// send future may be externally dropped before `SmpDriver` stamps or refuses
/// it. Only when `track.was_refused()` confirms zero wire bytes were written
/// may MARS teardown/settlement roll back the refused start's own obligations.
#[derive(Debug, Clone)]
pub(super) struct RefusedStartRollback {
    pub(super) track: TrackedSendHandle,
    pub(super) prior_request: SmpRequestFacts,
    pub(super) prior_active: bool,
}

/// Transport-level facts of what the server may still hold or owe on an
/// `[MC-SMP]` session, which decides how the session is settled (see
/// [`SmpSettlement`]).
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct SmpRequestFacts {
    /// Set when the packet of the last `[MC-SMP]` send was committed to the
    /// multiplexer, which writes it whole even if that send is then dropped.
    pub(super) send_committed: bool,
    /// The last committed `[MC-SMP]` packet did not end its message, so the
    /// server holds part of one (`MS-TDS 2.2.1.7`).
    pub(super) mid_message: bool,
    /// A message ended on this `[MC-SMP]` session (EOM, withdrawn with IGNORE or
    /// not) and its response's final packet has not been read: the server still
    /// owes it, whatever the client's statement state says.
    pub(super) response_owed: bool,
    /// A DONE or DONEPROC that ends the response
    /// ([`crate::token::tokens::DoneToken::ends_response`]), or an ATTENTION's
    /// acknowledgement, was read since the last message started: the server has
    /// finished the response, whatever packets still frame it.
    pub(super) response_done: bool,
    /// The last message was withdrawn with `EOM | IGNORE` and its answer (see
    /// [`answers_withdrawal`]) has not been read.
    pub(super) withdrawal_owed: bool,
    /// The next non-ignored EOM packet committed to `SmpDriver` is an
    /// `INSERT BULK` preamble, so committing it promotes `awaiting_bulk_load`
    /// atomically (before any response token is read).
    pub(super) pending_bulk_load_preamble: bool,
    /// An `INSERT BULK` preamble's EOM packet committed to the wire and neither
    /// a `BulkLoad` packet nor a confirmed rejection / `ATTENTION` has ended
    /// the obligation: the server may be waiting for bulk data (MS-TDS 2.2.6.1).
    pub(super) awaiting_bulk_load: bool,
    /// `settle_smp_session` observed a clean peer `FIN` (`SmpSettlement::Ended`)
    /// without skipping response data, so `smp_settlement()` preserves `Ended`
    /// (`skips_response() == false`) across `set_known_dead()`.
    pub(super) ended_cleanly: bool,
    /// Packet type of the message `mid_message` says is partly sent.
    partial_type: u8,
    /// PacketID for that message's next packet (MS-TDS 2.2.3.1.5).
    partial_next_id: u8,
    /// Packets of that message sent so far.
    pub(super) sent_packets: u32,
    /// The message's last packet waited for the peer's send credit, so its next
    /// one is written inline too ([`SMP_INLINE_PACKETS`]).
    pub(super) window_bound: bool,
}

impl SmpRequestFacts {
    /// Atomically updates request facts when an `[MC-SMP]` `DATA` packet is
    /// committed to the multiplexer.
    fn record_packet_committed(
        &mut self,
        packet: CommittedPacket,
        reset_dispatched: &mut bool,
        reset_stamp_track: &mut Option<TrackedSendHandle>,
        stamp_track: Option<TrackedSendHandle>,
        session: &SmpSession,
        reset_hook: Option<&Arc<dyn Fn(Option<TrackedSendHandle>) + Send + Sync>>,
    ) {
        self.send_committed = true;
        if !self.mid_message {
            self.response_done = false;
        }
        self.mid_message = !packet.is_eom;
        if packet.is_eom {
            // A message withdrawn with EOM | IGNORE is answered too, with a
            // DONE_ERROR (MS-TDS 2.2.1.7).
            self.response_owed = true;
            self.withdrawal_owed = packet.is_ignored;
            self.sent_packets = 0;
            self.window_bound = false;
            if self.pending_bulk_load_preamble {
                self.pending_bulk_load_preamble = false;
                if !packet.is_ignored && packet.packet_type != PacketType::Attention as u8 {
                    self.awaiting_bulk_load = true;
                }
            }
        } else {
            self.partial_type = packet.packet_type;
            self.partial_next_id = packet.packet_id.wrapping_add(1);
            self.sent_packets = self.sent_packets.saturating_add(1);
        }
        if packet.packet_type == PacketType::BulkLoad as u8 {
            self.awaiting_bulk_load = false;
        } else if packet.packet_type == PacketType::Attention as u8 {
            session.set_attention_outstanding(true);
        }
        if packet.carries_reset {
            *reset_dispatched = true;
            *reset_stamp_track = stamp_track.clone();
            if let Some(cb) = reset_hook {
                cb(stamp_track);
            }
        }
    }
}

/// The packets at the start of a message that are written on the sender's thread
/// when the multiplexer's writer is idle, as without MARS; its EOM packet is too
/// ([`SmpSession::send_data_with_hook`]). They fit the session's initial send
/// credit (`MC-SMP 3.1.3.1`), so handing them to the driver task only adds thread
/// handoffs: on Windows, a completion-port post per packet and a second wake of
/// the sender, which cost a 16 KiB statement 3.4% (lab P13). Later packets of a
/// long message go to the task, so its sender prepares the next one meanwhile:
/// all written inline, a streamed 1 MiB `nvarchar` insert lost its 4-7% gain over
/// MARS off. Even the first four cost a sender whose own thread is busy encoding
/// about 1% (P13: that insert +1.4%, a 2,000-row parameter array +0.8%). A packet
/// that suspended for the peer's credit is written inline anyway, and so is the
/// one after it: SQL Server grants credit two packets per `ACK`
/// (`docs/protocols/spec-ambiguities.md`, `MC-SMP 3.1.3.1`), and a sender that
/// waits for it has nothing to overlap with the task's write.
const SMP_INLINE_PACKETS: u32 = crate::connection::transport::smp::INITIAL_SMP_WINDOW;

/// How an `[MC-SMP]` session that a request used is settled before it is cached
/// again, decided from transport facts alone, so it also works once the parser
/// state that read the response is gone. Closing a session with `FIN` while its
/// request may still run on the server puts the server session in the kill state
/// (`docs/protocols/spec-ambiguities.md`, `MC-SMP 3.1.4.4`), so no kind but
/// `Close` ends one.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SmpSettlement {
    /// Nothing outstanding: the session can be cached as it is.
    Clean,
    /// The response was fully received but not all of it read: discarded locally.
    Discard,
    /// Not reusable, but no request of it can still be running: closing is safe.
    Close,
    /// The server closed the session (`MC-SMP 3.1.5.1.3`) after its response
    /// was read whole: nothing is outstanding or skipped, and the session is
    /// closed rather than cached.
    Ended,
    /// The response's final DONE, or an ATTENTION's acknowledgement, was read;
    /// only packets framing it remain.
    Tail,
    /// A message is partly sent, or was withdrawn and its DONE_ERROR is owed.
    Withdrawal,
    /// A request may still be running: cancelled with ATTENTION.
    Attention,
    /// A request may still be running and the session cannot be settled (an
    /// ATTENTION is already outstanding, or the transport already failed), or
    /// the peer closed the session with `FIN` before a withdrawal's plain
    /// `DONE_ERROR` was validated so shared connection state is unknown.
    Unsettleable,
}

impl SmpSettlement {
    /// Response data, which may change the environment or session state, is
    /// skipped unread.
    #[allow(dead_code)]
    pub(crate) fn skips_response(self) -> bool {
        matches!(self, Self::Discard | Self::Close | Self::Attention)
    }
}

/// The message that ends an unparsed drain (see `NetworkTransport::drain_unparsed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnparsedEnd {
    /// The end of a response whose final DONE was already read.
    FramingTail,
    /// As [`Self::FramingTail`], after an ATTENTION's acknowledgement, which only
    /// the waiting future holds until it is read: dropping this drain loses what
    /// the acknowledgement settled, such as a rollback, so it ends the session
    /// even before a packet is consumed.
    AckTail,
    /// The answer to a withdrawn message (see [`answers_withdrawal`]).
    Withdrawal,
    /// The acknowledgement of an ATTENTION.
    AttentionAck,
}

/// A DONE-family token's length (`MS-TDS 2.2.7.6`).
pub(super) const DONE_TOKEN_LEN: usize = 13;

/// Maintains a rolling window of the last `DONE_TOKEN_LEN` payload bytes.
fn push_trailing_bytes(last: &mut [u8; DONE_TOKEN_LEN], last_len: &mut usize, bytes: &[u8]) {
    if bytes.len() >= DONE_TOKEN_LEN {
        last.copy_from_slice(&bytes[bytes.len() - DONE_TOKEN_LEN..]);
        *last_len = DONE_TOKEN_LEN;
    } else if !bytes.is_empty() {
        let keep = (DONE_TOKEN_LEN - bytes.len()).min(*last_len);
        last.copy_within(*last_len - keep..*last_len, 0);
        last[keep..keep + bytes.len()].copy_from_slice(bytes);
        *last_len = keep + bytes.len();
    }
}

/// Decodes the status flags of a 13-byte DONE-family token (`MS-TDS 2.2.7.6`)
/// sitting at the end of `bytes`, if `bytes` ends with one.
fn trailing_done_status(bytes: &[u8]) -> Option<DoneStatus> {
    let tail = bytes
        .len()
        .checked_sub(DONE_TOKEN_LEN)
        .map(|i| &bytes[i..])?;
    if [
        TokenType::Done as u8,
        TokenType::DoneProc as u8,
        TokenType::DoneInProc as u8,
    ]
    .contains(&tail[0])
    {
        Some(DoneStatus::from(u16::from_le_bytes([tail[1], tail[2]])))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorSkipNext {
    ServerLen,
    ProcLen,
    Finish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadLenKind {
    Error,
    EnvChange,
    PlainU16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PrefixTokenState {
    #[default]
    ExpectToken,
    ReadLen {
        kind: ReadLenKind,
        lo: Option<u8>,
    },
    /// First body byte of `ENVCHANGE` (`0xE3`, `MS-TDS 2.2.7.9`): subtype `0x0F`
    /// (`PromoteTransaction`) places its `L_VARBYTE` DTC payload outside the
    /// 2-byte outer length, so disable prefix walking on `0x0F` instead of
    /// misreading DTC bytes as TDS tokens.
    EnvChangeSubType {
        body_len: usize,
    },
    /// 4-byte LE length of `SESSIONSTATE` (`0xE4`, `MS-TDS 2.2.7.21`).
    ReadU32Len {
        buf: [u8; 4],
        read: usize,
    },
    SkipBytes {
        remaining: usize,
        fatal_on_complete: bool,
    },
    ReadDoneStatus {
        lo: Option<u8>,
    },
    /// `MS-TDS 2.2.7.10` `ERROR` fixed prefix: 4-byte Number + 1-byte State + 1-byte Class.
    ErrorHeader {
        body_rem: usize,
        read: usize,
    },
    ErrorMsgLen {
        body_rem: usize,
        lo: Option<u8>,
        fatal: bool,
    },
    ErrorBVarCharLen {
        body_rem: usize,
        is_proc: bool,
        fatal: bool,
    },
    ErrorSkip {
        body_rem: usize,
        skip: usize,
        next: ErrorSkipNext,
        fatal: bool,
    },
    Inactive,
}

/// Walks unframed TDS tabular packets across discontiguous inbound chunks
/// (without allocating) and checks whether:
/// 1. Any complete `EOM` message ends in a 13-byte `DONE`-family token carrying
///    `DONE_SRVERROR` (`MS-TDS 2.2.7.6`), or
/// 2. Any structurally valid message-prefix `ERROR` token (`0xAA`,
///    `MS-TDS 2.2.7.10`) carries `Class >= FATAL_ERROR_SEVERITY` (20) — walking
///    only self-delimiting prefix tokens (`ERROR`, `INFO`, `ENVCHANGE`, and
///    `DONE`-family) and disabling on any other token (e.g. `COLMETADATA` /
///    `ROW`) until the next `EOM` so column payloads never false-positive.
#[derive(Debug, Clone)]
pub(crate) struct UnframedTdsServerErrorScanner {
    header: [u8; PacketWriter::PACKET_HEADER_SIZE],
    header_len: usize,
    payload_remaining: usize,
    packet_eom: bool,
    last: [u8; DONE_TOKEN_LEN],
    last_len: usize,
    prefix: PrefixTokenState,
    /// True once prefix scanning entered `Inactive` (e.g. on `COLMETADATA` or
    /// `ROW`) so `rearm_smp_fatal_scanner_at_token_boundary` knows an EOM
    /// packet may still hold unscanned post-`COLMETADATA` tokens while skipping
    /// rescanning in O(1) for pure control-token streams (`DONE`/`INFO`/etc.).
    prefix_dropped: bool,
    /// Cumulative TDS payload bytes fed into this scanner (header-stripped).
    total_payload_bytes: u64,
    /// Exact payload-byte coordinate where `prefix` entered `Inactive` (so
    /// `rearm_smp_fatal_scanner_at_token_boundary` skips in O(1) whenever
    /// `parser_pos < stop_payload_pos` and re-arms once `parser_pos >= stop_payload_pos`,
    /// immune to `working_buffer` compaction, coalesced packets, raw-read rows,
    /// and parser-vs-walker mismatches such as `0xFFFF` `MsgText`).
    stop_payload_pos: Option<u64>,
    /// Cumulative TDS payload byte offset immediately past the final byte of
    /// the first complete fatal `ERROR(>=20)` token verified by `feed_prefix`
    /// (surviving packet splits across `P1` / partial `P2` so
    /// `try_expose_retired_fatal_partial_packet` never reparses `P2` in isolation).
    fatal_end_payload_pos: Option<u64>,
    pub(crate) found: bool,
    pub(crate) malformed: bool,
}

impl Default for UnframedTdsServerErrorScanner {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl UnframedTdsServerErrorScanner {
    pub(crate) fn new(prior_non_eom_payload: &[u8]) -> Self {
        let dropped = !prior_non_eom_payload.is_empty();
        let mut scanner = Self {
            header: [0u8; PacketWriter::PACKET_HEADER_SIZE],
            header_len: 0,
            payload_remaining: 0,
            packet_eom: false,
            last: [0u8; DONE_TOKEN_LEN],
            last_len: 0,
            prefix: if dropped {
                PrefixTokenState::Inactive
            } else {
                PrefixTokenState::ExpectToken
            },
            prefix_dropped: dropped,
            total_payload_bytes: prior_non_eom_payload.len() as u64,
            stop_payload_pos: dropped.then_some(0),
            fatal_end_payload_pos: None,
            found: false,
            malformed: false,
        };
        push_trailing_bytes(
            &mut scanner.last,
            &mut scanner.last_len,
            prior_non_eom_payload,
        );
        scanner
    }

    pub(crate) fn is_inactive(&self) -> bool {
        self.prefix == PrefixTokenState::Inactive
    }

    fn check_eom(&mut self) {
        if trailing_done_status(&self.last[..self.last_len])
            .is_some_and(|status| status.contains(DoneStatus::SERVER_ERROR))
        {
            self.found = true;
        }
        self.last_len = 0;
        self.prefix = PrefixTokenState::ExpectToken;
    }

    /// Walks self-delimiting non-row prefix tokens (`ERROR`, `INFO`, `ENVCHANGE`
    /// excluding `0x0F` `PromoteTransaction`, `SESSIONSTATE`, `RETURNSTATUS`,
    /// `OFFSET`, `ORDER`, `TABNAME`, `COLINFO`, `LOGINACK`, `SSPI`, and
    /// `DONE`-family) across TDS payload slices, detecting structurally valid
    /// class-20+ `ERROR` tokens (`MS-TDS 2.2.7.10`) and complete `DONE_SRVERROR`
    /// tokens across arbitrary chunk boundaries and disabling immediately on any
    /// row/metadata/unsupported token.
    fn feed_prefix(&mut self, mut payload: &[u8]) -> usize {
        const MIN_ERROR_BODY_LEN: usize = 14;
        const MAX_SESSION_STATE_LEN: usize = 1024 * 1024;
        const ENVCHANGE_PROMOTE_TRANSACTION: u8 = 0x0F;
        let orig_len = payload.len();
        while !payload.is_empty() && !self.found {
            match self.prefix {
                PrefixTokenState::Inactive => return orig_len - payload.len(),
                PrefixTokenState::ExpectToken => {
                    let tok = payload[0];
                    payload = &payload[1..];
                    self.prefix = match tok {
                        // MS-TDS 2.2.7.10 ERROR
                        0xAA => PrefixTokenState::ReadLen {
                            kind: ReadLenKind::Error,
                            lo: None,
                        },
                        // MS-TDS 2.2.7.9 ENVCHANGE (subtype 0x0F needs special guard)
                        0xE3 => PrefixTokenState::ReadLen {
                            kind: ReadLenKind::EnvChange,
                            lo: None,
                        },
                        // MS-TDS 2.2.7.13 INFO, 2.2.7.17 ORDER, 2.2.7.22 SSPI,
                        // 2.2.7.14 LOGINACK, 2.2.7.23 TABNAME, 2.2.7.3 COLINFO
                        0xAB | 0xA9 | 0xED | 0xAD | 0xA4 | 0xA5 => PrefixTokenState::ReadLen {
                            kind: ReadLenKind::PlainU16,
                            lo: None,
                        },
                        // MS-TDS 2.2.7.21 SESSIONSTATE (4-byte LE length + body)
                        0xE4 => PrefixTokenState::ReadU32Len {
                            buf: [0; 4],
                            read: 0,
                        },
                        // MS-TDS 2.2.7.18 RETURNSTATUS (4 bytes) / 2.2.7.16 OFFSET (4 bytes)
                        0x79 | 0x78 => PrefixTokenState::SkipBytes {
                            remaining: 4,
                            fatal_on_complete: false,
                        },
                        // MS-TDS 2.2.7.6 / 2.2.7.7 / 2.2.7.8 DONE / DONEINPROC / DONEPROC
                        0xFD..=0xFF => PrefixTokenState::ReadDoneStatus { lo: None },
                        _ => PrefixTokenState::Inactive,
                    };
                }
                PrefixTokenState::ReadLen { kind, lo: None } => {
                    self.prefix = PrefixTokenState::ReadLen {
                        kind,
                        lo: Some(payload[0]),
                    };
                    payload = &payload[1..];
                }
                PrefixTokenState::ReadLen { kind, lo: Some(lo) } => {
                    let len = usize::from(u16::from_le_bytes([lo, payload[0]]));
                    payload = &payload[1..];
                    self.prefix = match kind {
                        ReadLenKind::Error => {
                            if len < MIN_ERROR_BODY_LEN {
                                PrefixTokenState::Inactive
                            } else {
                                PrefixTokenState::ErrorHeader {
                                    body_rem: len,
                                    read: 0,
                                }
                            }
                        }
                        ReadLenKind::EnvChange => {
                            if len == 0 {
                                PrefixTokenState::Inactive
                            } else {
                                PrefixTokenState::EnvChangeSubType { body_len: len }
                            }
                        }
                        ReadLenKind::PlainU16 => {
                            if len == 0 {
                                PrefixTokenState::ExpectToken
                            } else {
                                PrefixTokenState::SkipBytes {
                                    remaining: len,
                                    fatal_on_complete: false,
                                }
                            }
                        }
                    };
                }
                PrefixTokenState::EnvChangeSubType { body_len } => {
                    let sub_type = payload[0];
                    payload = &payload[1..];
                    let rest = body_len - 1;
                    self.prefix = if sub_type == ENVCHANGE_PROMOTE_TRANSACTION {
                        // MS-TDS 2.2.7.9: PromoteTransaction carries L_VARBYTE +
                        // 0x00 outside the 2-byte outer length; stop prefix walking
                        // until next EOM so DTC bytes are never parsed as tokens.
                        PrefixTokenState::Inactive
                    } else if rest == 0 {
                        PrefixTokenState::ExpectToken
                    } else {
                        PrefixTokenState::SkipBytes {
                            remaining: rest,
                            fatal_on_complete: false,
                        }
                    };
                }
                PrefixTokenState::ReadU32Len { mut buf, read } => {
                    let need = 4 - read;
                    let take = payload.len().min(need);
                    buf[read..read + take].copy_from_slice(&payload[..take]);
                    payload = &payload[take..];
                    let next_read = read + take;
                    if next_read < 4 {
                        self.prefix = PrefixTokenState::ReadU32Len {
                            buf,
                            read: next_read,
                        };
                    } else {
                        let len = u32::from_le_bytes(buf) as usize;
                        self.prefix = if len > MAX_SESSION_STATE_LEN {
                            PrefixTokenState::Inactive
                        } else if len == 0 {
                            PrefixTokenState::ExpectToken
                        } else {
                            PrefixTokenState::SkipBytes {
                                remaining: len,
                                fatal_on_complete: false,
                            }
                        };
                    }
                }
                PrefixTokenState::SkipBytes {
                    remaining,
                    fatal_on_complete,
                } => {
                    let take = payload.len().min(remaining);
                    payload = &payload[take..];
                    let left = remaining - take;
                    if left == 0 {
                        if fatal_on_complete {
                            self.found = true;
                            return orig_len - payload.len();
                        }
                        self.prefix = PrefixTokenState::ExpectToken;
                    } else {
                        self.prefix = PrefixTokenState::SkipBytes {
                            remaining: left,
                            fatal_on_complete,
                        };
                    }
                }
                PrefixTokenState::ReadDoneStatus { lo: None } => {
                    self.prefix = PrefixTokenState::ReadDoneStatus {
                        lo: Some(payload[0]),
                    };
                    payload = &payload[1..];
                }
                PrefixTokenState::ReadDoneStatus { lo: Some(lo) } => {
                    let status =
                        DoneStatus::from_bits_truncate(u16::from_le_bytes([lo, payload[0]]));
                    payload = &payload[1..];
                    self.prefix = PrefixTokenState::SkipBytes {
                        remaining: 10,
                        fatal_on_complete: status.contains(DoneStatus::SERVER_ERROR),
                    };
                }
                PrefixTokenState::ErrorHeader { body_rem, read } => {
                    let byte = payload[0];
                    payload = &payload[1..];
                    let next_read = read + 1;
                    let next_rem = body_rem - 1;
                    if next_read == 6 {
                        self.prefix = PrefixTokenState::ErrorMsgLen {
                            body_rem: next_rem,
                            lo: None,
                            fatal: byte >= crate::connection::tds_client::FATAL_ERROR_SEVERITY,
                        };
                    } else {
                        self.prefix = PrefixTokenState::ErrorHeader {
                            body_rem: next_rem,
                            read: next_read,
                        };
                    }
                }
                PrefixTokenState::ErrorMsgLen {
                    body_rem,
                    lo: None,
                    fatal,
                } => {
                    self.prefix = PrefixTokenState::ErrorMsgLen {
                        body_rem: body_rem - 1,
                        lo: Some(payload[0]),
                        fatal,
                    };
                    payload = &payload[1..];
                }
                PrefixTokenState::ErrorMsgLen {
                    body_rem,
                    lo: Some(lo),
                    fatal,
                } => {
                    let msg_chars = usize::from(u16::from_le_bytes([lo, payload[0]]));
                    payload = &payload[1..];
                    let next_rem = body_rem - 1;
                    let msg_bytes = msg_chars * 2;
                    if msg_bytes + 6 > next_rem {
                        self.prefix = PrefixTokenState::Inactive;
                    } else if msg_bytes == 0 {
                        self.prefix = PrefixTokenState::ErrorBVarCharLen {
                            body_rem: next_rem,
                            is_proc: false,
                            fatal,
                        };
                    } else {
                        self.prefix = PrefixTokenState::ErrorSkip {
                            body_rem: next_rem,
                            skip: msg_bytes,
                            next: ErrorSkipNext::ServerLen,
                            fatal,
                        };
                    }
                }
                PrefixTokenState::ErrorBVarCharLen {
                    body_rem,
                    is_proc,
                    fatal,
                } => {
                    let chars = usize::from(payload[0]);
                    payload = &payload[1..];
                    let next_rem = body_rem - 1;
                    let str_bytes = chars * 2;
                    if !is_proc {
                        if str_bytes + 5 > next_rem {
                            self.prefix = PrefixTokenState::Inactive;
                        } else if str_bytes == 0 {
                            self.prefix = PrefixTokenState::ErrorBVarCharLen {
                                body_rem: next_rem,
                                is_proc: true,
                                fatal,
                            };
                        } else {
                            self.prefix = PrefixTokenState::ErrorSkip {
                                body_rem: next_rem,
                                skip: str_bytes,
                                next: ErrorSkipNext::ProcLen,
                                fatal,
                            };
                        }
                    } else if next_rem != str_bytes + 4 {
                        self.prefix = PrefixTokenState::Inactive;
                    } else {
                        self.prefix = PrefixTokenState::ErrorSkip {
                            body_rem: next_rem,
                            skip: next_rem,
                            next: ErrorSkipNext::Finish,
                            fatal,
                        };
                    }
                }
                PrefixTokenState::ErrorSkip {
                    body_rem,
                    skip,
                    next,
                    fatal,
                } => {
                    let take = payload.len().min(skip);
                    payload = &payload[take..];
                    let left_skip = skip - take;
                    let left_rem = body_rem - take;
                    if left_skip > 0 {
                        self.prefix = PrefixTokenState::ErrorSkip {
                            body_rem: left_rem,
                            skip: left_skip,
                            next,
                            fatal,
                        };
                    } else {
                        match next {
                            ErrorSkipNext::ServerLen => {
                                self.prefix = PrefixTokenState::ErrorBVarCharLen {
                                    body_rem: left_rem,
                                    is_proc: false,
                                    fatal,
                                };
                            }
                            ErrorSkipNext::ProcLen => {
                                self.prefix = PrefixTokenState::ErrorBVarCharLen {
                                    body_rem: left_rem,
                                    is_proc: true,
                                    fatal,
                                };
                            }
                            ErrorSkipNext::Finish => {
                                if fatal {
                                    self.found = true;
                                    return orig_len - payload.len();
                                }
                                self.prefix = PrefixTokenState::ExpectToken;
                            }
                        }
                    }
                }
            }
        }
        orig_len - payload.len()
    }

    pub(crate) fn feed(&mut self, mut chunk: &[u8]) {
        if self.found || self.malformed {
            return;
        }
        while !chunk.is_empty() {
            if self.payload_remaining == 0 {
                let need = PacketWriter::PACKET_HEADER_SIZE - self.header_len;
                let take = chunk.len().min(need);
                self.header[self.header_len..self.header_len + take]
                    .copy_from_slice(&chunk[..take]);
                self.header_len += take;
                chunk = &chunk[take..];
                if self.header_len < PacketWriter::PACKET_HEADER_SIZE {
                    break;
                }
                let pkt_type = self.header[0];
                let is_eom = self.header[1] & PacketStatusFlags::Eom as u8 != 0;
                let pkt_len = usize::from(u16::from_be_bytes([self.header[2], self.header[3]]));
                if pkt_type != PacketType::TabularResult as u8
                    || pkt_len < PacketWriter::PACKET_HEADER_SIZE
                    || (pkt_len == PacketWriter::PACKET_HEADER_SIZE && !is_eom)
                {
                    self.malformed = true;
                    return;
                }
                self.header_len = 0;
                self.packet_eom = is_eom;
                self.payload_remaining = pkt_len - PacketWriter::PACKET_HEADER_SIZE;
                if self.payload_remaining == 0 {
                    self.check_eom();
                    if self.found {
                        return;
                    }
                }
                continue;
            }
            let take = chunk.len().min(self.payload_remaining);
            let slice = &chunk[..take];
            push_trailing_bytes(&mut self.last, &mut self.last_len, slice);
            if self.prefix != PrefixTokenState::Inactive {
                let consumed = self.feed_prefix(slice);
                if self.found {
                    self.fatal_end_payload_pos
                        .get_or_insert(self.total_payload_bytes + consumed as u64);
                    self.total_payload_bytes += take as u64;
                    return;
                }
                if self.prefix == PrefixTokenState::Inactive {
                    self.prefix_dropped = true;
                    self.stop_payload_pos
                        .get_or_insert(self.total_payload_bytes + consumed as u64);
                }
            }
            self.total_payload_bytes += take as u64;
            chunk = &chunk[take..];
            self.payload_remaining -= take;
            if self.payload_remaining == 0 && self.packet_eom {
                self.check_eom();
                if self.found {
                    return;
                }
            }
        }
    }

    /// Walks TDS packet headers and self-delimiting payload prefixes inside
    /// `chunk`, returning immediately once `self.found`, `self.malformed`, or
    /// `self.prefix == Inactive` (so re-arm probes on `N` coalesced `!EOM`
    /// `ROW` packets visit strictly O(1) bytes per row instead of O(N) suffix
    /// packets). Returns exact wire bytes visited.
    pub(super) fn feed_framed_prefix_until_inactive(&mut self, mut chunk: &[u8]) -> usize {
        let orig_len = chunk.len();
        if self.found || self.malformed || self.prefix == PrefixTokenState::Inactive {
            return 0;
        }
        while !chunk.is_empty() {
            if self.payload_remaining == 0 {
                let need = PacketWriter::PACKET_HEADER_SIZE - self.header_len;
                let take = chunk.len().min(need);
                self.header[self.header_len..self.header_len + take]
                    .copy_from_slice(&chunk[..take]);
                self.header_len += take;
                chunk = &chunk[take..];
                if self.header_len < PacketWriter::PACKET_HEADER_SIZE {
                    break;
                }
                let pkt_type = self.header[0];
                let is_eom = self.header[1] & PacketStatusFlags::Eom as u8 != 0;
                let pkt_len = usize::from(u16::from_be_bytes([self.header[2], self.header[3]]));
                if pkt_type != PacketType::TabularResult as u8
                    || pkt_len < PacketWriter::PACKET_HEADER_SIZE
                    || (pkt_len == PacketWriter::PACKET_HEADER_SIZE && !is_eom)
                {
                    self.malformed = true;
                    break;
                }
                self.header_len = 0;
                self.packet_eom = is_eom;
                self.payload_remaining = pkt_len - PacketWriter::PACKET_HEADER_SIZE;
                if self.payload_remaining == 0 {
                    self.prefix = PrefixTokenState::ExpectToken;
                }
                continue;
            }
            let take = chunk.len().min(self.payload_remaining);
            let slice = &chunk[..take];
            let consumed = self.feed_prefix(slice);
            self.total_payload_bytes += consumed as u64;
            if self.found {
                chunk = &chunk[consumed..];
                break;
            }
            if self.prefix == PrefixTokenState::Inactive {
                self.prefix_dropped = true;
                self.stop_payload_pos
                    .get_or_insert(self.total_payload_bytes);
                chunk = &chunk[consumed..];
                break;
            }
            chunk = &chunk[take..];
            self.payload_remaining -= take;
            if self.payload_remaining == 0 && self.packet_eom {
                self.prefix = PrefixTokenState::ExpectToken;
            }
        }
        orig_len - chunk.len()
    }
}

/// Whether `settlement` retains a fatal server error (`severity >= 20`) or a
/// `DONE_SRVERROR` token (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.7.6`).
fn settlement_has_fatal_error(settlement: &AttentionSettlement) -> bool {
    settlement.tokens.iter().any(|token| match token {
        Tokens::Done(done) | Tokens::DoneProc(done) | Tokens::DoneInProc(done) => {
            done.status.contains(DoneStatus::SERVER_ERROR)
        }
        Tokens::Error(err) => err.severity >= crate::connection::tds_client::FATAL_ERROR_SEVERITY,
        _ => false,
    })
}

/// Whether a terminal `DONE` status is a clean `EOM | IGNORE` withdrawal reply
/// (`MS-TDS 2.2.1.7`, `MS-TDS 2.2.7.6`): `DONE_ERROR` set, and none of `MORE`,
/// `ATTN`, `RPC_IN_BATCH`, or `SERVER_ERROR` set. Shared by parsed and unparsed
/// MARS withdrawal validators so nonterminal `DONE(0x0082)` is rejected by both.
pub(crate) fn is_clean_withdrawal_done(status: DoneStatus) -> bool {
    status.contains(DoneStatus::ERROR)
        && !status.intersects(
            DoneStatus::MORE
                | DoneStatus::ATTN
                | DoneStatus::RPC_IN_BATCH
                | DoneStatus::SERVER_ERROR,
        )
}

/// Minimum body length of a valid `MS-TDS 2.2.7.13` `INFO` token:
/// `Number(4) + State(1) + Class(1) + MsgLen(2) + ServerLen(1) + ProcLen(1) + Line(4)`.
const MIN_INFO_BODY_LEN: usize = 14;

/// Validates the accumulated prefix of a single-message `EOM | IGNORE`
/// withdrawal reply before `EOM` arrives, so any disqualifying or malformed
/// token (such as `ENVCHANGE`, `SESSIONSTATE`, `ERROR`, malformed `INFO` like
/// `AB 00 00`, nonterminal `DONE(0x0082)`, or trailing bytes after `DONE`)
/// fails closed immediately without awaiting another packet, while allowing
/// valid `INFO` tokens split across non-EOM packets to accumulate.
fn withdrawal_prefix_valid(prefix: &[u8]) -> bool {
    let mut rest = prefix;
    while rest.first() == Some(&(TokenType::Info as u8)) {
        let Some(&[low, high]) = rest.get(1..3) else {
            return true;
        };
        let declared = usize::from(u16::from_le_bytes([low, high]));
        if declared < MIN_INFO_BODY_LEN {
            return false;
        }
        let Some(next) = rest.get(3 + declared..) else {
            return true;
        };
        if crate::token::parsers::info_parser::buffered_info_token(&rest[1..])
            .is_none_or(|(_, consumed)| consumed != 2 + declared)
        {
            return false;
        }
        rest = next;
    }
    if rest.is_empty() {
        return true;
    }
    if rest[0] != TokenType::Done as u8 {
        return false;
    }
    if rest.len() > DONE_TOKEN_LEN {
        return false;
    }
    if rest.len() >= 3 {
        let status = DoneStatus::from(u16::from_le_bytes([rest[1], rest[2]]));
        if !is_clean_withdrawal_done(status) {
            return false;
        }
    }
    true
}

/// Whether `message`, a whole response, answers a message withdrawn with
/// `EOM | IGNORE`: a DONE with `DONE_ERROR` and without `MORE`, `ATTN`,
/// `RPC_IN_BATCH`, or `SRVERROR`, which shows the server discarded the message
/// and any reset it carried (`MS-TDS 2.2.1.7`), preceded by nothing but
/// structurally valid `INFO` tokens (`MS-TDS 2.2.7.13`, checked via
/// `buffered_info_token`). The spec promises the `DONE` alone; SQL Server
/// first reports a withdrawn bulk load's statement as terminated
/// (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.1.7`).
fn answers_withdrawal(message: &[u8]) -> bool {
    let mut rest = message;
    while rest.first() == Some(&(TokenType::Info as u8)) {
        let Some((_, consumed)) =
            crate::token::parsers::info_parser::buffered_info_token(&rest[1..])
        else {
            return false;
        };
        rest = &rest[1 + consumed..];
    }
    rest.len() == DONE_TOKEN_LEN
        && rest[0] == TokenType::Done as u8
        && is_clean_withdrawal_done(DoneStatus::from(u16::from_le_bytes([rest[1], rest[2]])))
}

impl NetworkTransport {
    /// Writes one TDS packet over an `[MC-SMP]` session, checking `deadline`
    /// again as the frame commits: credit granted after it sends nothing, which
    /// `timeout_at` alone, polling its future first, would not prevent.
    pub(super) async fn send_smp_until(
        &mut self,
        data: &[u8],
        deadline: Option<Instant>,
    ) -> TdsResult<()> {
        if self.known_dead {
            return Err(crate::error::Error::ConnectionClosed(
                "Cannot send: connection or session is closed or broken".to_string(),
            ));
        }
        if self.attention_outstanding() {
            self.set_known_dead();
            return Err(crate::error::Error::ConnectionClosed(
                "Cannot send: an earlier ATTENTION is still unacknowledged on this SMP session"
                    .to_string(),
            ));
        }
        let Some(dl) = deadline else {
            return self.send_smp_bounded(data, None, None, None, true).await;
        };
        // Bound the entire standalone `send_until` / `send_smp_until` future
        // with exact per-poll and post-synchronous-completion expiry checks
        // (`thread:5116795875`) while keeping committed-send facts recorded by
        // `send_smp_bounded` and leaving `PacketWriter`'s separate
        // `send_bounded(..., false)` accounting path untouched.
        let fut = self.send_smp_bounded(data, Some(dl), Some(dl), None, true);
        let sleep = tokio::time::sleep_until(dl);
        tokio::pin!(fut);
        tokio::pin!(sleep);
        std::future::poll_fn(|cx| {
            if Instant::now() >= dl {
                return std::task::Poll::Ready(Err(crate::error::Error::TimeoutError(
                    crate::error::TimeoutErrorType::String(
                        "Timed out waiting for SMP send completion".to_string(),
                    ),
                )));
            }
            if let std::task::Poll::Ready(res) = fut.as_mut().poll(cx) {
                return std::task::Poll::Ready(match res {
                    Ok(()) if Instant::now() >= dl => Err(crate::error::Error::TimeoutError(
                        crate::error::TimeoutErrorType::String(
                            "Timed out waiting for SMP send completion".to_string(),
                        ),
                    )),
                    other => other,
                });
            }
            if sleep.as_mut().poll(cx).is_ready() {
                return std::task::Poll::Ready(Err(crate::error::Error::TimeoutError(
                    crate::error::TimeoutErrorType::String(
                        "Timed out waiting for SMP send completion".to_string(),
                    ),
                )));
            }
            std::task::Poll::Pending
        })
        .await
    }

    /// Writes one TDS packet over an `[MC-SMP]` session with separate precommit
    /// gating (`precommit_deadline`, `cancel`), postcommit driver stall
    /// watchdog (`watchdog_deadline`, strictly `None` for ordinary queries so
    /// local query timeouts never abort shared physical I/O, `#9`), and
    /// `postcommit_interrupt` (`false` only under `PacketWriter` so `PacketWriter`
    /// accounts committed EOM packets; `true` for standalone `send_until`,
    /// `Round-21 #4`).
    pub(super) async fn send_smp_bounded(
        &mut self,
        data: &[u8],
        precommit_deadline: Option<Instant>,
        watchdog_deadline: Option<Instant>,
        cancel: Option<&crate::core::CancelHandle>,
        postcommit_interrupt: bool,
    ) -> TdsResult<()> {
        if self.known_dead {
            return Err(crate::error::Error::ConnectionClosed(
                "Cannot send: connection or session is closed or broken".to_string(),
            ));
        }
        if self.attention_outstanding() {
            self.set_known_dead();
            return Err(crate::error::Error::ConnectionClosed(
                "Cannot send: an earlier ATTENTION is still unacknowledged on this SMP session"
                    .to_string(),
            ));
        }
        // A FIN the server sent while another session's response streamed may
        // still be unread. A request then reaches a session the server closed,
        // which ignores it (MC-SMP 3.1.5.1.1, FIN SENT), and its response read
        // finds the FIN: the outcome a FIN in flight has with eager reads.
        if let Err(err) = self.frame_previous_response(data).await {
            if (self.has_unframed_smp_bytes()
                || self.tds_read_buffer.get_remaining_byte_count() > 0
                || self.attention_settlement.is_some())
                && let Some(TransportIo::Smp(smp)) = self.stream.as_ref()
                && let Some(disp) = smp.carrier_disposition.as_ref()
            {
                disp.mark_dirty_inbound();
            }
            return Err(err);
        }
        let before_active = self.smp_request_may_be_active();
        let Some(TransportIo::Smp(smp)) = self.stream.as_mut() else {
            return Err(crate::error::Error::ConnectionClosed(
                "Cannot send: connection has been closed".to_string(),
            ));
        };
        let SmpTransportIo {
            session,
            on_reset_enqueued,
            reset_dispatch_gate,
            carrier_disposition,
            refused_start_rollback,
            refused_start_clean,
            ..
        } = smp.as_mut();
        let packet = CommittedPacket::from_bytes(data);
        let is_attention = packet.packet_type == PacketType::Attention as u8;
        let inline = packet.is_eom
            || self.smp_request.sent_packets < SMP_INLINE_PACKETS
            || self.smp_request.window_bound;
        let hook = if packet.carries_reset {
            on_reset_enqueued.clone()
        } else {
            None
        };
        let dispatch_gate = if packet.carries_reset {
            reset_dispatch_gate.as_deref()
        } else {
            None
        };
        let session: &SmpSession = session;
        // A new request's first packet: response data queued meanwhile
        // would be read as its response (see `frame_previous_response`).
        let message_start = !self.smp_request.mid_message && !is_attention;
        let start_epoch = message_start.then(|| session.recv_payload_epoch());
        let before = (
            self.smp_request,
            self.reset_dispatched,
            self.reset_stamp_track.clone(),
        );
        let reset_dispatched = &mut self.reset_dispatched;
        let reset_stamp_track = &mut self.reset_stamp_track;
        let request = &mut self.smp_request;
        let res = session
            .send_data_gated(
                data,
                precommit_deadline,
                cancel,
                SendOptions {
                    // The response cannot start before the EOM packet, so only it
                    // waits for the wire; a failed earlier write kills the
                    // transport, which this EOM send or the next read reports. A
                    // request's first packet waits too, as the driver may still
                    // refuse it when it stamps it.
                    await_write: message_start || packet.is_eom,
                    inline,
                    require_drained: message_start,
                    track_stamp_refusal: message_start,
                    watchdog_deadline,
                    postcommit_interrupt,
                },
                dispatch_gate,
                |stamp_track| {
                    if !is_attention {
                        *refused_start_clean = false;
                        *refused_start_rollback = if message_start {
                            stamp_track.clone().map(|track| RefusedStartRollback {
                                track,
                                prior_request: before.0,
                                prior_active: before_active,
                            })
                        } else {
                            None
                        };
                    }
                    request.record_packet_committed(
                        packet,
                        reset_dispatched,
                        reset_stamp_track,
                        stamp_track,
                        session,
                        hook.as_ref(),
                    );
                },
            )
            .await;
        match res {
            Ok(waited_for_peer) => {
                if !is_attention {
                    *refused_start_rollback = None;
                    *refused_start_clean = false;
                }
                self.smp_request.window_bound = waited_for_peer && !packet.is_eom;
                Ok(())
            }
            Err(err) => {
                // A refused request start is rolled back while the shared
                // connection is alive (a shared failure reports the same error
                // kinds but keeps its facts); the reset hook's call is not
                // undone, and a sender dropped once queued keeps its
                // response/partial-message facts as sent while any stamp-time
                // or peer-FIN refusal of `RESETCONNECTION` is recorded on the
                // session and reconciled across `settle_smp_session`, teardown,
                // and `take_reset_dispatched` (even after stream detach). Any
                // closed or refused send marks this transport dead; a
                // pre-commit deadline expiry leaves a healthy session alive.
                let refused = message_start
                    && !session.is_dead()
                    && matches!(
                        err,
                        crate::error::Error::ProtocolError(_)
                            | crate::error::Error::ConnectionClosed(_)
                    );
                if refused {
                    let track_dirty = refused_start_rollback
                        .as_ref()
                        .is_some_and(|rb| rb.track.was_refused_dirty());
                    // Monotonic tier order: probe `io.rx` BEFORE `entry.core`
                    // so bytes moving `io.rx -> entry.core` cannot slip unseen
                    // between tiers (#6 variant).
                    let saw_payload = session.mux_rx_holds_payload() == Some(true)
                        || session.has_queued_recv_bytes()
                        || start_epoch.is_some_and(|epoch| session.recv_payload_epoch() != epoch);
                    let dirty = matches!(err, crate::error::Error::ProtocolError(_))
                        || track_dirty
                        || saw_payload
                        || carrier_disposition
                            .as_ref()
                            .is_some_and(|d| d.is_dirty_inbound() || d.is_fatal_inbound());
                    if (matches!(err, crate::error::Error::ProtocolError(_))
                        || track_dirty
                        || saw_payload)
                        && let Some(disp) = carrier_disposition.as_ref()
                    {
                        disp.mark_dirty_inbound();
                    }
                    (
                        self.smp_request,
                        self.reset_dispatched,
                        self.reset_stamp_track,
                    ) = before;
                    self.smp_request.send_committed = false;
                    *refused_start_rollback = None;
                    *refused_start_clean = !before_active && !dirty;
                }
                if session.is_dead()
                    || refused
                    || matches!(err, crate::error::Error::ConnectionClosed(_))
                {
                    self.set_known_dead();
                }
                Err(err)
            }
        }
    }

    /// Captures the negotiated transport metadata needed to create sibling
    /// [`NetworkTransport`] instances over `[MC-SMP]` sessions.
    #[allow(dead_code)]
    pub(crate) fn smp_transport_template(&self) -> SmpTransportTemplate {
        SmpTransportTemplate {
            encryption: self.encryption,
            packet_size: self.packet_size,
            server_spid: self.server_spid,
            encryption_setting: self.encryption_setting,
            use_tds74_tls_wrapping: self.use_tds74_tls_wrapping,
            column_encryption_supported: self.column_encryption_supported,
            data_classification_version: self.data_classification_version,
        }
    }

    /// Extracts the raw post-login [`Stream`] so
    /// [`SmpMultiplexer`](crate::connection::transport::smp::SmpMultiplexer)
    /// can take exclusive ownership of it when activating MARS.
    ///
    /// The multiplexer reads frames from the stream's next byte, so bytes the
    /// transport already read past the login response would be lost to it.
    #[allow(dead_code)]
    pub(crate) fn take_raw_stream(&mut self) -> TdsResult<Box<dyn Stream>> {
        if self.tds_read_buffer.pending_bytes > 0
            || self.tds_read_buffer.get_remaining_byte_count() > 0
        {
            return Err(crate::error::Error::ProtocolError(
                "The server sent data after the login response; MARS cannot start".to_string(),
            ));
        }
        match self.stream.take() {
            Some(TransportIo::Direct(shared)) => shared.into_inner(),
            Some(TransportIo::Smp(smp)) => {
                self.stream = Some(TransportIo::Smp(smp));
                Err(crate::error::Error::ImplementationError(
                    "Cannot extract raw stream: transport is already in SMP mode".to_string(),
                ))
            }
            None => Err(crate::error::Error::ConnectionClosed(
                "Cannot activate SMP: transport stream is closed".to_string(),
            )),
        }
    }

    /// Wraps a logical [`SmpSession`] into a [`NetworkTransport`] sharing the
    /// connection's negotiated settings.
    #[allow(dead_code)]
    pub(crate) fn from_smp_session(session: SmpSession, template: &SmpTransportTemplate) -> Self {
        debug!(
            sid = session.sid(),
            "Created NetworkTransport over SMP session"
        );
        Self::from_parts(
            Some(TransportIo::Smp(Box::new(SmpTransportIo {
                session: Arc::new(session),
                pending: bytes::Bytes::new(),
                pending_offset: 0,
                pending_pre_stamp: false,
                last_read_pre_stamp: false,
                working_pre_stamp: false,
                message_pre_stamp: false,
                framed_pre_stamp: false,
                on_reset_enqueued: None,
                reset_dispatch_gate: None,
                carrier_disposition: None,
                refused_start_rollback: None,
                refused_start_clean: false,
                inbound_fatal_scanner: UnframedTdsServerErrorScanner::default(),
                delivered_payload_bytes: 0,
                active_row_wire_end_col: None,
                #[cfg(test)]
                rearm_scan_bytes_for_test: 0,
                #[cfg(test)]
                wire_end_bitmap_scans_for_test: 0,
                unended_packets: 0,
            }))),
            None,
            template,
            template.packet_size as usize,
        )
    }

    /// Builds a parked [`NetworkTransport`] carrying negotiated metadata without
    /// an active stream, used by the primary MARS `TdsClient` while idle so
    /// cached `[MC-SMP]` sessions remain in the session cache.
    ///
    /// Nothing is read through a parked transport, so its read buffer starts
    /// empty; `reset_reader` sizes it on first use. A parked placeholder is built
    /// on every MARS session release.
    #[allow(dead_code)]
    pub(crate) fn from_smp_template_parked(template: &SmpTransportTemplate) -> Self {
        Self::from_parts(None, None, template, 0)
    }

    /// Installs a hook called outside SMP locks once an SMP packet carrying
    /// `RESETCONNECTION`/`RESETCONNECTIONSKIPTRAN` is committed to `SmpDriver`
    /// (see `SmpTransportIo::on_reset_enqueued`).
    #[allow(dead_code)]
    pub(crate) fn set_on_reset_enqueued(
        &mut self,
        hook: Option<Arc<dyn Fn(Option<TrackedSendHandle>) + Send + Sync>>,
    ) {
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.on_reset_enqueued = hook;
            if smp.on_reset_enqueued.is_none() {
                smp.reset_dispatch_gate = None;
            }
        }
    }

    /// Installs the carrier dispatch gate (`CARRIER_OPEN -> CARRIER_DISPATCHED`
    /// and mechanical refusal handle slot) claimed under `entry.core` before
    /// stamping or queuing a reset-carrying packet.
    pub(crate) fn set_reset_dispatch_gate(
        &mut self,
        gate: Option<Arc<crate::connection::transport::smp::shared::CarrierDispatchGate>>,
    ) {
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.reset_dispatch_gate = gate;
        }
    }

    /// Attaches the shared per-checkout MARS carrier disposition so pre-enqueue
    /// dirty refusals (`frame_previous_response` / `require_drained`) are
    /// visible to `ResetCarrierGuard::drop` on reverse drop order.
    pub(crate) fn set_carrier_disposition(
        &mut self,
        disposition: Option<Arc<crate::connection::mars::MarsClientDisposition>>,
    ) {
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.carrier_disposition = disposition;
        }
    }

    /// Drops a reset armed on this transport and the record of one dispatched.
    /// A MARS reset is armed per request by its carrier guard, so a cached
    /// session must not keep one for whichever request checks it out next.
    #[allow(dead_code)]
    pub(crate) fn clear_reset_arm(&mut self) {
        self.pending_reset = ResetConnectionMode::None;
        self.reset_dispatched = false;
        self.reset_stamp_track = None;
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.carrier_disposition = None;
            smp.refused_start_rollback = None;
            smp.refused_start_clean = false;
        }
    }

    /// Clears `reset_dispatched` when the queued `RESETCONNECTION` frame that
    /// set it was refused without reaching the wire (at `SmpDriver::stamp_cmd`
    /// or linearized on peer `FIN`), including after stream detach.
    pub(super) fn reconcile_refused_reset(&mut self) {
        if self
            .reset_stamp_track
            .as_ref()
            .is_some_and(TrackedSendHandle::was_refused)
        {
            self.reset_dispatched = false;
            self.reset_stamp_track = None;
        }
    }

    /// Rolls back a dropped queued request start's own transport obligations
    /// (`response_owed`, `mid_message`, `reset_dispatched`) once the driver has
    /// confirmed zero wire bytes were written (`TrackedSendHandle::was_refused`),
    /// preserving any unrelated pre-existing obligations and leaving `Pending`
    /// or stamped sends untouched (fail-closed).
    pub(crate) fn reconcile_refused_start(&mut self) {
        let rolled_back = if let Some(TransportIo::Smp(smp)) = self.stream.as_mut()
            && smp
                .refused_start_rollback
                .as_ref()
                .is_some_and(|rb| rb.track.was_refused())
        {
            let rb = smp.refused_start_rollback.take().expect("checked above");
            let dirty = rb.track.was_refused_dirty()
                || smp
                    .carrier_disposition
                    .as_ref()
                    .is_some_and(|d| d.is_dirty_inbound() || d.is_fatal_inbound());
            if rb.track.was_refused_dirty()
                && let Some(disp) = smp.carrier_disposition.as_ref()
            {
                disp.mark_dirty_inbound();
            }
            smp.refused_start_clean = !rb.prior_active && !dirty;
            Some(rb.prior_request)
        } else {
            None
        };
        if let Some(prior) = rolled_back {
            self.smp_request = prior;
            self.smp_request.send_committed = false;
            self.set_known_dead();
        }
        self.reconcile_refused_reset();
    }

    /// True when an active unverified reset `carrier_disposition` is currently
    /// attached to this `[MC-SMP]` transport.
    pub(crate) fn has_carrier_disposition(&self) -> bool {
        matches!(
            self.stream.as_ref(),
            Some(TransportIo::Smp(smp)) if smp.carrier_disposition.is_some()
        )
    }

    /// Probes the multiplexer's undispatched read buffer (`io.rx`) once for
    /// this session (`None` if non-SMP, `Some(probe)` otherwise).
    pub(crate) fn probe_smp_rx_payload(&self) -> Option<Option<bool>> {
        self.smp_session().map(SmpSession::mux_rx_holds_payload)
    }

    /// As [`Self::probe_smp_rx_payload`], depositing any deferred failure hook
    /// into `deferred_sink` inside `SmpIoGuard::drop` (unwind-safe) so callers
    /// holding outer `MarsConnection` locks can release them first.
    pub(crate) fn probe_smp_rx_payload_into(
        &self,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> Option<Option<bool>> {
        self.smp_session()
            .map(|session| session.mux_rx_holds_payload_into(deferred_sink))
    }

    /// Direct non-I/O counterpart to [`Self::probe_smp_rx_payload_into`] that
    /// inspects a free cell even when driver demand (`task_wanted`) is set,
    /// still waking the driver on unlock (`Round-23 #5`).
    pub(crate) fn probe_smp_rx_payload_direct_into(
        &self,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> Option<Option<bool>> {
        self.smp_session()
            .map(|session| session.mux_rx_holds_payload_direct_into(deferred_sink))
    }

    /// Unlocked counterpart to [`Self::probe_smp_rx_payload_direct_into`]
    /// (`Round-28 #1`).
    pub(crate) fn probe_smp_rx_payload_direct(&self) -> Option<Option<bool>> {
        self.smp_session()
            .map(SmpSession::mux_rx_holds_payload_direct)
    }

    /// Evaluates whether an already-collected [`Self::probe_smp_rx_payload`]
    /// result leaves an unscannable inbound payload possible for this session.
    pub(crate) fn rx_probe_is_unscannable(&self, rx_probe: Option<Option<bool>>) -> bool {
        let Some(probe) = rx_probe else {
            return false;
        };
        self.smp_session()
            .is_some_and(|session| session.rx_probe_is_unscannable(probe))
    }

    /// True when this `[MC-SMP]` session was closed cleanly by the peer
    /// (`FinReceived`) with zero skipped response bytes — either:
    /// - `!self.known_dead` (a clean idle/cached/withdrawn session that received
    ///   `FIN`, possibly preceded only by zero-length `DATA` frames per
    ///   `MC-SMP 2.2.5`), or
    /// - `self.known_dead && (self.smp_request.ended_cleanly || smp.refused_start_clean)`
    ///   (marked dead solely by clean settlement or a confirmed zero-byte
    ///   request-start refusal on clean peer `FIN`),
    ///
    /// with no active request, withdrawal, unread/unframed bytes, or dirty/fatal
    /// carrier history.
    pub(crate) fn is_clean_peer_fin_without_payload(&self) -> bool {
        self.is_clean_peer_fin_without_payload_with_rx_probe(self.probe_smp_rx_payload())
    }

    /// As [`Self::is_clean_peer_fin_without_payload`], reusing an already-collected
    /// [`Self::probe_smp_rx_payload`] result so callers never double-probe `io.rx`.
    pub(crate) fn is_clean_peer_fin_without_payload_with_rx_probe(
        &self,
        rx_probe: Option<Option<bool>>,
    ) -> bool {
        let Some(TransportIo::Smp(smp)) = self.stream.as_ref() else {
            return false;
        };
        // Check `FinReceived && !has_queued_recv_bytes()` rather than
        // `ended_by_peer()` so zero-byte `DATA` frames (`MC-SMP 2.2.5`) queued
        // ahead of `FIN` do not falsely classify a clean peer closure as dirty.
        // Also exempt a clean `CARRIER_RELEASED` gate refusal (`refused_start_clean`
        // on `Established`, requiring confirmed clean `rx_probe == Some(Some(false))`)
        // so disposing an orphaned carrier that sent zero wire bytes never
        // aborts a sibling's transaction or disables session recovery.
        let clean_state = match smp.session.state() {
            SmpSessionState::FinReceived => rx_probe != Some(Some(true)),
            SmpSessionState::Established if smp.refused_start_clean => {
                rx_probe == Some(Some(false))
            }
            _ => false,
        };
        if smp.session.is_dead() || !clean_state || smp.session.has_queued_recv_bytes() {
            return false;
        }
        if smp
            .carrier_disposition
            .as_ref()
            .is_some_and(|d| d.is_dirty_inbound() || d.is_fatal_inbound())
        {
            return false;
        }
        if self.smp_request_may_be_active() || self.smp_request.withdrawal_owed {
            return false;
        }
        let unread = self.tds_read_buffer.get_remaining_byte_count() > 0
            || self.attention_settlement.is_some();
        let unframed = self.has_unframed_smp_bytes();
        if unread || unframed {
            return false;
        }
        !self.known_dead || self.smp_request.ended_cleanly || smp.refused_start_clean
    }

    /// True strictly for a clean losing carrier orphan (`Established &&
    /// refused_start_clean`, zero queued/buffered/unframed/dirty/fatal bytes)
    /// whose `io.rx` probe was transiently contended (`rx_probe == Some(None)`).
    /// Lets disposal defer RX verification to `SmpReadCell`'s Dekker release
    /// instead of spuriously retiring sibling transactions on an empty busy cell.
    pub(crate) fn is_clean_losing_carrier_awaiting_rx_probe(
        &self,
        rx_probe: Option<Option<bool>>,
    ) -> bool {
        let Some(TransportIo::Smp(smp)) = self.stream.as_ref() else {
            return false;
        };
        if smp.session.is_dead()
            || smp.session.state() != SmpSessionState::Established
            || !smp.refused_start_clean
            || rx_probe != Some(None)
            || smp.session.has_queued_recv_bytes()
        {
            return false;
        }
        if smp
            .carrier_disposition
            .as_ref()
            .is_some_and(|d| d.is_dirty_inbound() || d.is_fatal_inbound())
        {
            return false;
        }
        if self.smp_request_may_be_active() || self.smp_request.withdrawal_owed {
            return false;
        }
        let unread = self.tds_read_buffer.get_remaining_byte_count() > 0
            || self.attention_settlement.is_some();
        let unframed = self.has_unframed_smp_bytes();
        !(unread || unframed)
    }

    /// True when this `[MC-SMP]` session's physical multiplexer has already
    /// finalized a clean empty terminal RX snapshot (`terminal_rx_finalized &&
    /// !truncated_rx_on_failure`) while this transport itself was completely
    /// clean and idle (no active request, no unvalidated withdrawal, and zero
    /// unread/unframed/fatal bytes), so rejecting it from the session cache or
    /// dropping an idle child must not disable session recovery. Remains `false`
    /// while any in-flight read still holds `SmpReadCell` unfinalized.
    pub(crate) fn is_clean_physically_dead_without_payload(&self) -> bool {
        self.smp_session()
            .is_some_and(SmpSession::mux_terminal_rx_finalized_clean)
            && !self.has_unread_or_fatal_smp_data()
    }

    /// True when this `[MC-SMP]` transport holds unread/unframed inbound bytes,
    /// an unapplied attention settlement, a fatal unread server error, or an
    /// active/unvalidated request obligation — evaluated directly from session
    /// queues and buffers so it remains accurate after the multiplexer is dead.
    pub(crate) fn has_unread_or_fatal_smp_data(&self) -> bool {
        self.tds_read_buffer.get_remaining_byte_count() > 0
            || self.attention_settlement.is_some()
            || self.has_unframed_smp_bytes()
            || self.unread_has_fatal_error()
            || self.smp_request_may_be_active()
            || self.smp_request.withdrawal_owed
    }

    /// Synchronously probes already-readable frames on this transport's
    /// `[MC-SMP]` multiplexer regardless of demand mode, so queued peer
    /// `DATA`/`FIN` frames or EOF become visible to [`Self::smp_settlement`].
    pub(crate) fn probe_smp_arrived(&self) -> crate::connection::transport::smp::ReuseProbe {
        match self.smp_session() {
            Some(session) => session.probe_arrived(),
            None => crate::connection::transport::smp::ReuseProbe::Stopped,
        }
    }

    /// Awaits a fresh catch-up pass on this transport's `[MC-SMP]` multiplexer
    /// so partial frames in `io.rx` or backlogs beyond one inline budget are
    /// dispatched to their sessions before inspecting [`Self::smp_settlement`].
    pub(crate) async fn see_smp_arrived(&self) -> bool {
        let Some(TransportIo::Smp(smp)) = self.stream.as_ref() else {
            return false;
        };
        let session = Arc::clone(&smp.session);
        session.see_arrived().await
    }

    /// Returns a weak handle to the underlying `[MC-SMP]` session when attached.
    pub(crate) fn smp_session_weak(&self) -> Option<std::sync::Weak<SmpSession>> {
        match self.stream.as_ref() {
            Some(TransportIo::Smp(smp)) => Some(Arc::downgrade(&smp.session)),
            _ => None,
        }
    }

    /// Drains and validates strictly one single-message `EOM | IGNORE`
    /// withdrawal reply (`[INFO*] DONE(DONE_ERROR)`) within `deadline`,
    /// failing closed immediately on any disqualifying prefix token, premature
    /// EOM, trailing payload, or exact-deadline expiry.
    pub(crate) async fn drain_withdrawal_answer(&mut self, deadline: Instant) -> TdsResult<()> {
        self.drain_unparsed_inner(deadline, UnparsedEnd::Withdrawal, true)
            .await
    }

    #[cfg(test)]
    pub(crate) fn smp_response_owed(&self) -> bool {
        self.smp_request.response_owed
    }

    /// Arms (or disarms) promotion of `awaiting_bulk_load` when the next
    /// non-ignored EOM packet commits to `SmpDriver`.
    #[allow(dead_code)]
    pub(crate) fn set_pending_bulk_load_preamble(&mut self, pending: bool) {
        self.smp_request.pending_bulk_load_preamble = pending;
    }

    /// Clears `awaiting_bulk_load` once the server has confirmed rejection of
    /// the `INSERT BULK` preamble (a complete `SqlServerError` through final
    /// `DONE`).
    #[allow(dead_code)]
    pub(crate) fn clear_awaiting_bulk_load(&mut self) {
        self.smp_request.awaiting_bulk_load = false;
    }

    /// True when an `INSERT BULK` preamble committed to the wire and the
    /// bulk-load obligation has not yet been cleared by a `BulkLoad` packet,
    /// confirmed rejection, or `ATTENTION` acknowledgement.
    #[allow(dead_code)]
    pub(crate) fn awaiting_bulk_load(&self) -> bool {
        self.smp_request.awaiting_bulk_load
    }

    /// The server waits for the bulk data an INSERT BULK preamble announced; any
    /// other request on the session would fail, so it is cancelled first.
    #[cfg(test)]
    pub(crate) fn note_awaiting_bulk_load(&mut self) {
        self.smp_request.awaiting_bulk_load = true;
    }

    pub(super) fn smp_session(&self) -> Option<&SmpSession> {
        match self.stream.as_ref() {
            Some(TransportIo::Smp(smp)) => Some(smp.session.as_ref()),
            _ => None,
        }
    }

    pub(super) fn attention_outstanding(&self) -> bool {
        self.smp_session()
            .is_some_and(SmpSession::attention_outstanding)
    }

    /// An ATTENTION's acknowledgement was read: the request it cancelled is over,
    /// a bulk load it cancelled included, and so is its response, whichever
    /// DONE-family token acknowledged it: `MS-TDS 2.2.7.6` defines ATTN on DONE,
    /// but DONEPROC and DONEINPROC are accepted too. The parser records the end
    /// only for a DONE or DONEPROC that would end an ordinary response.
    pub(super) fn note_attention_acknowledged(&mut self) {
        if let Some(session) = self.smp_session() {
            session.set_attention_outstanding(false);
        }
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.clear_pre_stamp_on_attention_ack();
        }
        self.smp_request.awaiting_bulk_load = false;
        self.smp_request.response_done = true;
        if self.tds_read_buffer.end_of_message {
            self.smp_request.response_owed = false;
            self.smp_request.withdrawal_owed = false;
        }
    }

    /// True when the TDS packet most recently framed on this `[MC-SMP]`
    /// transport belonged to a pre-stamp inbound message (lock-free).
    pub(super) fn smp_framed_pre_stamp(&self) -> bool {
        matches!(
            self.stream.as_ref(),
            Some(TransportIo::Smp(smp)) if smp.framed_pre_stamp
        )
    }

    /// A request on this `[MC-SMP]` session may still be running on the server,
    /// which a `FIN` would put in the kill state (`docs/protocols/spec-ambiguities.md`,
    /// `MC-SMP 3.1.4.4`): part of a message is sent, a response is owed whose
    /// final DONE, or an ATTENTION's acknowledgement, was not read, bulk data is
    /// awaited, or an ATTENTION is unacknowledged.
    fn smp_request_may_be_active(&self) -> bool {
        self.smp_request.mid_message
            || (self.smp_request.response_owed && !self.smp_request.response_done)
            || self.smp_request.awaiting_bulk_load
            || self.attention_outstanding()
    }

    /// Whether `tds_read_buffer` holds unread bytes of an already-complete
    /// (`EOM`) response whose trailing 13-byte `DONE`-family token carries
    /// `DONE_SRVERROR`.
    fn unread_complete_message_has_server_error(&self) -> bool {
        self.tds_read_buffer.end_of_message
            && self.tds_read_buffer.get_remaining_byte_count() > 0
            && trailing_done_status(
                &self.tds_read_buffer.working_buffer[..self.tds_read_buffer.buffer_length],
            )
            .is_some_and(|status| status.contains(DoneStatus::SERVER_ERROR))
    }

    /// True when the continuous byte-0-aligned `inbound_fatal_scanner` has
    /// already observed a fatal `DONE_SRVERROR` or class-20+ `ERROR` token.
    pub(super) fn inbound_fatal_scanner_found(&self) -> bool {
        matches!(
            self.stream.as_ref(),
            Some(TransportIo::Smp(smp)) if smp.inbound_fatal_scanner.found
        )
    }

    /// Latches `inbound_fatal_scanner.found`, retires the shared `[MC-SMP]`
    /// connection immediately on parsed fatal tokens (`ERROR(>=20)` /
    /// `DONE_SRVERROR`), and advances/re-arms `inbound_fatal_scanner.prefix`
    /// once the parser passes `stop_payload_pos` (O(1) skip while
    /// `parser_pos < stop_payload_pos`, automatic re-arm after `COLMETADATA`,
    /// `ROW`, 1-byte zero-column `ROW`/`NBCROW`, raw-read rows + `DONE(MORE)`,
    /// or walker-vs-parser edge cases like `0xFFFF` `MsgText`).
    pub(super) fn note_smp_parsed_token(&mut self, token: &crate::token::tokens::Tokens) {
        let fatal = match token {
            crate::token::tokens::Tokens::Error(err) => {
                err.severity >= crate::connection::tds_client::FATAL_ERROR_SEVERITY
            }
            crate::token::tokens::Tokens::Done(d)
            | crate::token::tokens::Tokens::DoneProc(d)
            | crate::token::tokens::Tokens::DoneInProc(d) => {
                d.status.contains(DoneStatus::SERVER_ERROR)
            }
            _ => false,
        };
        if fatal && let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.inbound_fatal_scanner.found = true;
            if let Some(disp) = smp.carrier_disposition.as_ref() {
                disp.mark_fatal_inbound();
            }
            // MS-TDS 2.2.7.6 / 2.2.7.10, docs/protocols/spec-ambiguities.md:
            // retire the shared [MC-SMP] connection immediately upon parsing a
            // fatal ERROR(>=20) or DONE_SRVERROR so siblings cannot keep sending
            // onto a doomed pipe before check-in or drop (matching TdsClient).
            self.mark_connection_broken();
            return;
        }
        self.rearm_smp_fatal_scanner_at_token_boundary();
    }

    /// Latches `inbound_fatal_scanner.found` and retires the shared `[MC-SMP]`
    /// connection immediately when a buffered control token consumed directly
    /// from `working_buffer` is a `DONE`-family token with `DONE_SRVERROR`.
    pub(super) fn note_smp_buffered_control_token(&mut self, token_bytes: &[u8]) {
        if matches!(token_bytes.first(), Some(0xFD..=0xFF))
            && token_bytes.len() >= 3
            && (u16::from_le_bytes([token_bytes[1], token_bytes[2]])
                & DoneStatus::SERVER_ERROR.bits())
                != 0
            && let Some(TransportIo::Smp(smp)) = self.stream.as_mut()
        {
            smp.inbound_fatal_scanner.found = true;
            if let Some(disp) = smp.carrier_disposition.as_ref() {
                disp.mark_fatal_inbound();
            }
            self.mark_connection_broken();
        }
    }

    /// Marks the start of a new row header on SMP transports, computing
    /// `wire_row_end_col()` once per row and immediately re-arming if zero wire
    /// bytes remain (0-column `ROW` or all-NULL `NBCROW`). Non-MARS transports
    /// return in O(1) without touching `pause_state` or any `NBCROW` bitmap.
    pub(super) fn note_smp_row_started(
        &mut self,
        pause_state: &crate::io::token_stream::RowPauseState,
    ) {
        let Some(TransportIo::Smp(smp)) = self.stream.as_mut() else {
            return;
        };
        #[cfg(test)]
        {
            smp.wire_end_bitmap_scans_for_test += 1;
        }
        let end_col = pause_state.wire_row_end_col();
        if pause_state.next_column_index >= end_col {
            smp.active_row_wire_end_col = None;
            self.rearm_smp_fatal_scanner_at_token_boundary();
        } else {
            smp.active_row_wire_end_col = Some(end_col);
        }
    }

    /// Marks the start of a new row that paused immediately inside a PLP column
    /// (e.g. `receive_row_into` returning `RowReadResult::PlpPaused`), computing
    /// its `wire_row_end_col()` once so finishing the PLP terminator re-arms
    /// instead of inheriting stale state from a previous row.
    pub(super) fn note_smp_plp_row_started(
        &mut self,
        pause_state: &crate::io::token_stream::RowPauseState,
    ) {
        let Some(TransportIo::Smp(smp)) = self.stream.as_mut() else {
            return;
        };
        #[cfg(test)]
        {
            smp.wire_end_bitmap_scans_for_test += 1;
        }
        smp.active_row_wire_end_col = Some(pause_state.wire_row_end_col());
    }

    /// Re-arms the SMP fatal scanner once when `next_col` reaches the cached
    /// `active_row_wire_end_col` (O(1) integer comparison with zero bitmap scans
    /// on both non-MARS and SMP column exits).
    pub(super) fn maybe_rearm_smp_at_wire_row_end(&mut self, next_col: usize) {
        let Some(TransportIo::Smp(smp)) = self.stream.as_mut() else {
            return;
        };
        let Some(end_col) = smp.active_row_wire_end_col else {
            return;
        };
        if next_col >= end_col {
            smp.active_row_wire_end_col = None;
            self.rearm_smp_fatal_scanner_at_token_boundary();
        }
    }

    #[cfg(test)]
    pub(crate) fn smp_rearm_perf_counters_for_test(&self) -> (usize, usize) {
        match self.stream.as_ref() {
            Some(TransportIo::Smp(smp)) => (
                smp.rearm_scan_bytes_for_test,
                smp.wire_end_bitmap_scans_for_test,
            ),
            _ => (0, 0),
        }
    }

    /// Re-arms `inbound_fatal_scanner.prefix` from the exact verified token or
    /// wire-row-end boundary at `working_buffer[buffer_position..buffer_length]`
    /// through already-dequeued `pending_bytes` and `smp.pending`:
    /// - Returns in O(1) when the scanner is already aligned on a control-token
    ///   stream (`!prefix_dropped && !is_inactive()`) OR while `parser_pos` has
    ///   not yet passed `stop_payload_pos` (compaction-invariant and
    ///   coalesced-packet-invariant via `delivered_payload_bytes - unread`).
    /// - Stops immediately (O(1) per row) the instant the prefix probe hits a
    ///   non-walked token (`COLMETADATA`/`ROW`/`NBCROW`) inside `rem`,
    ///   `pending_bytes`, or `smp.pending` (`feed_framed_prefix_until_inactive`).
    /// - Retires the shared `[MC-SMP]` multiplexer immediately (`mark_connection_broken`)
    ///   both when `found` was already latched on entry (e.g. `DONE_SRVERROR`)
    ///   and when any buffered tier reveals `ERROR(>=20)`, while preserving
    ///   buffered diagnostics.
    /// - Mirrors fatal latches and updated prefix state into `carrier_disposition`
    ///   when attached so reverse-order `ResetCarrierGuard::drop` catches
    ///   post-`COLMETADATA`/post-row fatal errors before waking waiting siblings.
    pub(super) fn rearm_smp_fatal_scanner_at_token_boundary(&mut self) {
        let Some(TransportIo::Smp(smp)) = self.stream.as_mut() else {
            return;
        };
        smp.active_row_wire_end_col = None;
        if smp.inbound_fatal_scanner.found {
            if let Some(disp) = smp.carrier_disposition.as_ref() {
                disp.mark_fatal_inbound();
            }
            self.mark_connection_broken();
            return;
        }
        if smp.inbound_fatal_scanner.malformed {
            return;
        }
        let rem_start = self.tds_read_buffer.buffer_position;
        let rem_end = self.tds_read_buffer.buffer_length;
        let unread = (rem_end - rem_start) as u64;
        let parser_pos = smp.delivered_payload_bytes.saturating_sub(unread);
        if let Some(stop_pos) = smp.inbound_fatal_scanner.stop_payload_pos {
            // Every `PrefixTokenState::Inactive` transition consumes at least
            // 1 byte of the stopped token, so every earlier token boundary has
            // `parser_pos < stop_pos`, while a 1-byte zero-column `ROW`/`NBCROW`
            // finishes at `parser_pos == stop_pos` and must re-arm.
            if parser_pos < stop_pos {
                return;
            }
        } else if !smp.inbound_fatal_scanner.prefix_dropped
            && !smp.inbound_fatal_scanner.is_inactive()
        {
            return;
        }
        let has_readahead =
            self.tds_read_buffer.pending_bytes > 0 || smp.pending_offset < smp.pending.len();
        if rem_start == rem_end && self.tds_read_buffer.end_of_message && !has_readahead {
            smp.inbound_fatal_scanner.prefix = PrefixTokenState::ExpectToken;
            smp.inbound_fatal_scanner.prefix_dropped = false;
            smp.inbound_fatal_scanner.stop_payload_pos = None;
            if let Some(disp) = smp.carrier_disposition.as_ref() {
                disp.sync_fatal_scanner(&smp.inbound_fatal_scanner);
            }
            return;
        }
        let mut probe = UnframedTdsServerErrorScanner::default();
        if rem_start < rem_end {
            let rem = &self.tds_read_buffer.working_buffer[rem_start..rem_end];
            let consumed = probe.feed_prefix(rem);
            probe.total_payload_bytes += consumed as u64;
            #[cfg(test)]
            {
                smp.rearm_scan_bytes_for_test += consumed;
            }
            if probe.found {
                smp.inbound_fatal_scanner.found = true;
                smp.inbound_fatal_scanner
                    .fatal_end_payload_pos
                    .get_or_insert(parser_pos + probe.total_payload_bytes);
                if let Some(disp) = smp.carrier_disposition.as_ref() {
                    disp.mark_fatal_inbound();
                }
                self.mark_connection_broken();
                return;
            }
            if probe.is_inactive() {
                // `probe` stopped mid-buffer before reaching the wire tail:
                // record ONLY `stop_payload_pos` and `prefix_dropped` without
                // overwriting `smp.inbound_fatal_scanner.prefix` (which `feed()`
                // already reset to `ExpectToken` at an already-fed EOM so a
                // subsequent message after `Discard` is still scanned from byte 0!).
                smp.inbound_fatal_scanner.prefix_dropped = true;
                smp.inbound_fatal_scanner.stop_payload_pos =
                    Some(parser_pos + probe.total_payload_bytes);
                if let Some(disp) = smp.carrier_disposition.as_ref() {
                    disp.sync_fatal_scanner(&smp.inbound_fatal_scanner);
                }
                return;
            }
        }
        if self.tds_read_buffer.end_of_message {
            if !has_readahead {
                smp.inbound_fatal_scanner.prefix = PrefixTokenState::ExpectToken;
                smp.inbound_fatal_scanner.prefix_dropped = false;
                smp.inbound_fatal_scanner.stop_payload_pos = None;
                if let Some(disp) = smp.carrier_disposition.as_ref() {
                    disp.sync_fatal_scanner(&smp.inbound_fatal_scanner);
                }
                return;
            }
            probe.prefix = PrefixTokenState::ExpectToken;
        }
        if self.tds_read_buffer.pending_bytes > 0 {
            let start = self.tds_read_buffer.pending_bytes_offset;
            let end = start + self.tds_read_buffer.pending_bytes;
            let pending_slice = &self.tds_read_buffer.working_buffer[start..end];
            let _visited = probe.feed_framed_prefix_until_inactive(pending_slice);
            #[cfg(test)]
            {
                smp.rearm_scan_bytes_for_test += _visited;
            }
            if probe.found {
                smp.inbound_fatal_scanner.found = true;
                smp.inbound_fatal_scanner
                    .fatal_end_payload_pos
                    .get_or_insert(parser_pos + probe.total_payload_bytes);
                if let Some(disp) = smp.carrier_disposition.as_ref() {
                    disp.mark_fatal_inbound();
                }
                self.mark_connection_broken();
                return;
            }
            if probe.is_inactive() {
                smp.inbound_fatal_scanner.prefix_dropped = true;
                smp.inbound_fatal_scanner.stop_payload_pos =
                    Some(parser_pos + probe.total_payload_bytes);
                if let Some(disp) = smp.carrier_disposition.as_ref() {
                    disp.sync_fatal_scanner(&smp.inbound_fatal_scanner);
                }
                return;
            }
        }
        if smp.pending_offset < smp.pending.len() {
            let tail = &smp.pending[smp.pending_offset..];
            let _visited = probe.feed_framed_prefix_until_inactive(tail);
            #[cfg(test)]
            {
                smp.rearm_scan_bytes_for_test += _visited;
            }
            if probe.found {
                smp.inbound_fatal_scanner.found = true;
                smp.inbound_fatal_scanner
                    .fatal_end_payload_pos
                    .get_or_insert(parser_pos + probe.total_payload_bytes);
                if let Some(disp) = smp.carrier_disposition.as_ref() {
                    disp.mark_fatal_inbound();
                }
                self.mark_connection_broken();
                return;
            }
            if probe.is_inactive() {
                smp.inbound_fatal_scanner.prefix_dropped = true;
                smp.inbound_fatal_scanner.stop_payload_pos =
                    Some(parser_pos + probe.total_payload_bytes);
                if let Some(disp) = smp.carrier_disposition.as_ref() {
                    disp.sync_fatal_scanner(&smp.inbound_fatal_scanner);
                }
                return;
            }
        }
        if !probe.malformed {
            smp.inbound_fatal_scanner.prefix = probe.prefix;
            smp.inbound_fatal_scanner.prefix_dropped = false;
            smp.inbound_fatal_scanner.stop_payload_pos = None;
            if let Some(disp) = smp.carrier_disposition.as_ref() {
                disp.sync_fatal_scanner(&smp.inbound_fatal_scanner);
            }
        }
    }

    /// Resets the continuous inbound fatal scanner before caching a verified
    /// clean idle session for reuse.
    pub(crate) fn reset_inbound_fatal_scanner(&mut self) {
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            let SmpTransportIo {
                session: _,
                pending: _,
                pending_offset: _,
                pending_pre_stamp: _,
                last_read_pre_stamp: _,
                working_pre_stamp: _,
                message_pre_stamp: _,
                framed_pre_stamp: _,
                on_reset_enqueued: _,
                reset_dispatch_gate: _,
                carrier_disposition: _,
                refused_start_rollback: _,
                refused_start_clean: _,
                inbound_fatal_scanner,
                delivered_payload_bytes,
                active_row_wire_end_col,
                #[cfg(test)]
                    rearm_scan_bytes_for_test: _,
                #[cfg(test)]
                    wire_end_bitmap_scans_for_test: _,
                unended_packets: _,
            } = &mut **smp;
            *inbound_fatal_scanner = UnframedTdsServerErrorScanner::default();
            *delivered_payload_bytes = 0;
            *active_row_wire_end_col = None;
        }
    }

    /// When eager fatal retirement (`5114461635`) aborts the physical SMP stream
    /// while a partial TDS packet in `working_buffer[base_offset..base_offset + bytes_available]`
    /// already holds a complete fatal `ERROR(>=20)` token, exposes that buffered
    /// prefix once so `TdsClient` surfaces the exact SQL error number/severity
    /// instead of `ConnectionClosed`.
    pub(super) fn try_expose_retired_fatal_partial_packet(
        &mut self,
        base_offset: usize,
        bytes_available: usize,
    ) -> bool {
        let Some(TransportIo::Smp(smp)) = self.stream.as_ref() else {
            return false;
        };
        if !smp.inbound_fatal_scanner.found || bytes_available <= PacketWriter::PACKET_HEADER_SIZE {
            return false;
        }
        let Some(fatal_end) = smp.inbound_fatal_scanner.fatal_end_payload_pos else {
            return false;
        };
        let declared_len = usize::from(u16::from_be_bytes([
            self.tds_read_buffer.working_buffer[base_offset + 2],
            self.tds_read_buffer.working_buffer[base_offset + 3],
        ]));
        let pkt_type = self.tds_read_buffer.working_buffer[base_offset];
        if pkt_type != PacketType::TabularResult as u8
            || declared_len <= bytes_available
            || declared_len > self.tds_read_buffer.max_packet_size
        {
            return false;
        }
        // Use the verified cumulative payload endpoint recorded by `feed` /
        // `rearm` rather than reparsing `P2` in isolation so `ERROR(>=20)`
        // tokens split across `P1` and partial `P2` (at tag, severity, or text)
        // are exposed once and never re-exposed once `delivered_payload_bytes`
        // reaches `fatal_end`.
        let cur = smp.delivered_payload_bytes;
        let next = cur.saturating_add((bytes_available - PacketWriter::PACKET_HEADER_SIZE) as u64);
        if cur >= fatal_end || next < fatal_end {
            return false;
        }
        if let Some(disp) = smp.carrier_disposition.as_ref() {
            disp.mark_fatal_inbound();
        }
        self.tds_read_buffer.pending_bytes = 0;
        self.tds_read_buffer.pending_bytes_offset = 0;
        self.tds_read_buffer.end_of_message = false;
        true
    }

    /// Scans this `[MC-SMP]` session's `recv_queue` with the transport's
    /// authoritative `inbound_fatal_scanner` under a single `entry.core` lock,
    /// returning `(found_fatal, exact_epochs)` (`Round-20 #4`).
    pub(crate) fn scan_smp_queue_with_exact_epochs(&self) -> Option<(bool, (u64, u64))> {
        let TransportIo::Smp(smp) = self.stream.as_ref()? else {
            return None;
        };
        Some(
            smp.session
                .scan_recv_queue_with_exact_epochs(&smp.inbound_fatal_scanner),
        )
    }

    pub(crate) fn smp_inbound_fatal_scanner_clone(&self) -> Option<UnframedTdsServerErrorScanner> {
        let TransportIo::Smp(smp) = self.stream.as_ref()? else {
            return None;
        };
        Some(smp.inbound_fatal_scanner.clone())
    }

    /// Whether unread buffered or queued state on this transport carries a
    /// fatal server error (`DONE_SRVERROR` or class-20+ `ERROR`), including
    /// continuous incremental scanning (re-armed at verified token and
    /// wire-row-end boundaries) and any fatal token retained in an unapplied
    /// `attention_settlement`.
    pub(crate) fn unread_has_fatal_error(&self) -> bool {
        self.unread_has_fatal_error_with_exact_epochs().0
    }

    /// Evaluates [`Self::unread_has_fatal_error`] while capturing the exact
    /// synchronized `(enqueued, dequeued)` payload epochs under the same
    /// `entry.core` lock as the `recv_queue` scan (`thread:5116536529`), so
    /// frames arriving after the scan are never marked as already inspected.
    pub(crate) fn unread_has_fatal_error_with_exact_epochs(&self) -> (bool, Option<(u64, u64)>) {
        let buffered_fatal = self.unread_complete_message_has_server_error()
            || self
                .attention_settlement
                .as_deref()
                .is_some_and(settlement_has_fatal_error);
        if let Some((queue_fatal, epochs)) = self.scan_smp_queue_with_exact_epochs() {
            (buffered_fatal || queue_fatal, Some(epochs))
        } else {
            (buffered_fatal, None)
        }
    }

    fn retire_for_fatal_error(session: &SmpSession) {
        if session.is_dead() {
            debug!(
                sid = session.sid(),
                "Marking a failed MARS connection retired: server reported a fatal session error"
            );
        } else {
            warn!(
                sid = session.sid(),
                "Retiring the MARS connection: server reported a fatal session error"
            );
        }
        session.retire_connection();
    }

    /// Ends the connection instead of leaving a live `[MC-SMP]` session whose
    /// request may still be running to a `FIN` or to a later release, logging
    /// `cause`. This is the backstop for every path that drops, closes or fails
    /// such a session without settling it; the connection would fail on its next
    /// request otherwise. It also retires the connection, whatever the session's
    /// state, while a withdrawal's answer is owed (its plain `DONE_ERROR` was
    /// never validated, so connection-wide state is unknown), or when unread
    /// state holds a fatal server error / `DONE_SRVERROR`.
    ///
    /// A connection that already failed is marked retired too: its failure hook
    /// may not have decided yet whether it recovers, and the request releases its
    /// admission once the session is gone.
    #[cold]
    #[inline(never)]
    pub(crate) fn retire_if_request_may_be_active(&self, cause: &str) {
        let Some(session) = self.smp_session() else {
            return;
        };
        if self.unread_has_fatal_error() {
            Self::retire_for_fatal_error(session);
            return;
        }
        let unvalidated_withdrawal = self.smp_request.withdrawal_owed;
        if !unvalidated_withdrawal
            && (session.state() != SmpSessionState::Established
                || !self.smp_request_may_be_active())
        {
            return;
        }
        if session.is_dead() {
            debug!(
                sid = session.sid(),
                "Marking a failed MARS connection retired: a session whose request may still \
                 run or whose withdrawal was not validated {cause}"
            );
        } else {
            warn!(
                sid = session.sid(),
                "Retiring the MARS connection: a session whose request may still run or whose \
                 withdrawal was not validated {cause}"
            );
        }
        session.retire_connection();
    }

    /// Marks this transport dead and, on `[MC-SMP]`, retires the shared
    /// physical connection immediately (as after a class-20+ `ERROR` or
    /// `DONE_SRVERROR`: SQL Server kills the whole MARS connection, taking up
    /// to ~2 s when a sibling is blocked mid-result).
    #[cold]
    #[inline(never)]
    pub(super) fn mark_connection_broken(&mut self) {
        self.smp_request.ended_cleanly = false;
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.refused_start_rollback = None;
            smp.refused_start_clean = false;
        }
        if let Some(session) = self.smp_session() {
            Self::retire_for_fatal_error(session);
        }
        self.known_dead = true;
    }

    /// Marks this transport dead. A `[MC-SMP]` session whose request may still
    /// run can then never be settled, and releasing it would retire the
    /// connection (`SmpSettlement::Unsettleable`), so it is retired now: the
    /// request's caller may hold that release off while the other sessions wait
    /// on a connection that may be stalled. SqlClient likewise breaks the
    /// connection when an attention goes unacknowledged.
    #[cold]
    #[inline(never)]
    pub(super) fn set_known_dead(&mut self) {
        if !std::mem::replace(&mut self.known_dead, true) {
            self.retire_if_request_may_be_active("failed before it was settled");
        }
    }

    /// Cached, socket-free liveness: true once this transport was marked dead
    /// locally or its shared `[MC-SMP]` multiplexer observed failure/retirement.
    pub(super) fn is_known_dead_cached(&self) -> bool {
        self.known_dead
            || match &self.stream {
                Some(TransportIo::Smp(smp)) => smp.session.is_dead(),
                _ => false,
            }
    }

    /// How this `[MC-SMP]` session is settled before it is cached again; see
    /// [`SmpSettlement`].
    #[allow(dead_code)]
    pub(crate) fn smp_settlement(&self) -> SmpSettlement {
        let Some(session) = self.smp_session() else {
            return SmpSettlement::Close;
        };
        if session.is_dead() {
            return SmpSettlement::Close;
        }
        match session.state() {
            SmpSessionState::Established => self.open_session_settlement(session),
            // Closed by the server (MC-SMP 3.1.5.1.3), so nothing of it can still
            // run. A response read whole skips nothing; the packets framing its
            // final DONE were queued before the FIN, and the tail read checks them.
            SmpSessionState::FinReceived => match self.open_session_settlement(session) {
                SmpSettlement::Clean if session.ended_by_peer() => SmpSettlement::Ended,
                SmpSettlement::Tail => SmpSettlement::Tail,
                _ if self.smp_request.withdrawal_owed => SmpSettlement::Unsettleable,
                SmpSettlement::Close
                    if self.smp_request.ended_cleanly && session.ended_by_peer() =>
                {
                    SmpSettlement::Ended
                }
                _ => SmpSettlement::Close,
            },
            SmpSessionState::FinSent | SmpSessionState::Closed => SmpSettlement::Close,
        }
    }

    /// True when any of the three `[MC-SMP]` inbound byte layers still holds
    /// unframed payload bytes: `tds_read_buffer.pending_bytes`, the unconsumed
    /// tail of the current SMP `DATA` payload (`smp.pending`), or a separate
    /// non-empty `DATA` frame queued in `SmpSessionCore.recv_queue`. Frames the
    /// multiplexer has read but not yet dispatched to the session are not seen
    /// here; the next request start is refused over them as it is stamped.
    pub(crate) fn has_unframed_smp_bytes(&self) -> bool {
        self.tds_read_buffer.pending_bytes > 0
            || matches!(
                self.stream.as_ref(),
                Some(TransportIo::Smp(smp))
                    if smp.pending_offset < smp.pending.len()
                        || smp.session.has_queued_recv_bytes()
            )
    }

    /// [`Self::smp_settlement`] of a session both sides keep open.
    fn open_session_settlement(&self, session: &SmpSession) -> SmpSettlement {
        let unread = self.tds_read_buffer.get_remaining_byte_count() > 0
            || self.attention_settlement.is_some();
        let unframed = self.has_unframed_smp_bytes();
        if !self.smp_request_may_be_active() {
            // Owed with nothing active means the response's final DONE, or an
            // ATTENTION's acknowledgement, was read: whatever is unframed is its
            // framing, which the tail read checks.
            return if self.known_dead {
                SmpSettlement::Close
            } else if self.smp_request.response_owed {
                SmpSettlement::Tail
            } else if unframed {
                SmpSettlement::Close
            } else if unread {
                SmpSettlement::Discard
            } else {
                SmpSettlement::Clean
            };
        }
        if self.known_dead || session.attention_outstanding() {
            return SmpSettlement::Unsettleable;
        }
        if self.smp_request.mid_message {
            // No response can be under way for a message the server does not
            // have whole (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.3.1.2`).
            return if unread || unframed {
                SmpSettlement::Unsettleable
            } else {
                SmpSettlement::Withdrawal
            };
        }
        if self.smp_request.withdrawal_owed {
            return SmpSettlement::Withdrawal;
        }
        SmpSettlement::Attention
    }

    /// Returns `true` when this SMP-backed transport is healthy and has no
    /// unread/pending bytes, response still owed, unsettled attention state, or
    /// partly sent message, so it can safely be returned to the MARS session
    /// cache.
    #[allow(dead_code)]
    pub(crate) fn is_smp_clean(&self) -> bool {
        self.smp_settlement() == SmpSettlement::Clean
    }

    /// Receive-window growth this transport's `[MC-SMP]` session holds, in
    /// packets; `0` without one.
    #[allow(dead_code)]
    pub(crate) fn smp_granted_growth(&self) -> u32 {
        match self.stream.as_ref() {
            Some(TransportIo::Smp(smp)) => smp.session.granted_growth(),
            _ => 0,
        }
    }

    /// Frees this transport's `[MC-SMP]` receive arena before the session idles
    /// in the MARS session cache.
    #[allow(dead_code)]
    pub(crate) fn release_smp_recv_arena(&self) {
        if let Some(TransportIo::Smp(smp)) = self.stream.as_ref() {
            smp.session.release_recv_arena();
        }
    }

    #[cfg(test)]
    pub(crate) fn tds_read_buffer_remaining_for_test(&self) -> usize {
        self.tds_read_buffer.get_remaining_byte_count()
    }

    #[cfg(test)]
    pub(crate) fn smp_recv_arena_capacity(&self) -> Option<usize> {
        self.smp_session().map(SmpSession::recv_arena_capacity)
    }

    #[cfg(test)]
    pub(crate) fn smp_session_for_test(&self) -> &SmpSession {
        self.smp_session().expect("an [MC-SMP] transport")
    }

    /// The server closed this transport's `[MC-SMP]` session. While a response
    /// streams on the connection nobody may be reading its stream, so this first
    /// dispatches what arrived.
    #[cfg(any(test, feature = "test-util"))]
    #[allow(dead_code)]
    pub(crate) fn smp_closed_by_server(&self) -> bool {
        self.smp_session().is_some_and(|session| {
            session.dispatch_received();
            session.state() == SmpSessionState::FinReceived
        })
    }

    /// Clones the out-of-band attention sender handle (Direct stream or SMP session).
    pub(super) fn attention_sender(&self) -> Option<AttentionSender> {
        match self.stream.as_ref()? {
            TransportIo::Direct(shared) => Some(AttentionSender::Direct(shared.clone())),
            TransportIo::Smp(smp) => Some(AttentionSender::Smp(Arc::clone(&smp.session))),
        }
    }

    /// Settles this `[MC-SMP]` session by its [`SmpSettlement`] using transport
    /// facts alone, all within `deadline`, so it is clean afterwards. Fails, and
    /// marks the transport known-dead, when it cannot be settled (including when
    /// a peer `FIN` or trailing unframed bytes observed during the drain leave
    /// the session non-reusable). After a failed or dropped settlement
    /// (including peer `FIN` while a withdrawal packet still waits for send
    /// credit), callers must re-read [`Self::smp_settlement`]: `Ended` means
    /// the peer closed cleanly with no response data skipped, `Close` reports
    /// [`SmpSettlement::skips_response`] so shared state is invalidated, and
    /// `Unsettleable` retires the shared connection (on the next settle, close,
    /// abort, or drop).
    #[allow(dead_code)]
    pub(crate) async fn settle_smp_session(&mut self, deadline: Instant) -> TdsResult<()> {
        let initial = self.smp_settlement();
        let unread_fatal = self.unread_has_fatal_error();
        // Kept for a client that is gone; settling discards them unread.
        let discarded_attention_settlement = self.attention_settlement.take().is_some();
        if unread_fatal {
            self.reconcile_refused_reset();
            self.mark_connection_broken();
            self.tds_read_buffer.reset_to_length(0);
            return Err(crate::error::Error::ConnectionClosed(
                "The MARS session cannot be settled".to_string(),
            ));
        }
        let result = match initial {
            SmpSettlement::Clean => Ok(()),
            SmpSettlement::Discard => {
                self.discard_unread();
                Ok(())
            }
            SmpSettlement::Tail => {
                self.drain_unparsed(deadline, UnparsedEnd::FramingTail)
                    .await
            }
            SmpSettlement::Withdrawal => self.withdraw_unparsed(deadline).await,
            SmpSettlement::Attention => self.cancel_unparsed(deadline).await,
            SmpSettlement::Close | SmpSettlement::Ended | SmpSettlement::Unsettleable => {
                Err(crate::error::Error::ConnectionClosed(
                    "The MARS session cannot be settled".to_string(),
                ))
            }
        };
        self.reconcile_refused_reset();
        // Reclassify after draining: a peer FIN queued behind the final packet
        // (or unsolicited trailing bytes) can leave the session `Ended` or
        // `Close` instead of `Clean`.
        let post = result.as_ref().ok().map(|()| self.smp_settlement());
        let result = match post {
            Some(SmpSettlement::Clean) => Ok(()),
            Some(_) => Err(crate::error::Error::ConnectionClosed(
                "The MARS session cannot be settled".to_string(),
            )),
            None => result,
        };
        if result.is_err() {
            // Preserve no-skip provenance (`ended_cleanly = true`) across
            // `set_known_dead()` when the peer closed cleanly with zero skipped
            // response bytes: pre-drain `Ended` / payload-free clean `Close`
            // (e.g. idle cached session with zero-byte `DATA` per `MC-SMP 2.2.5`
            // + `FIN`), or `Clean` / `Tail` / `Withdrawal` draining cleanly to
            // `Ended` or payload-free clean `Close`. Strictly excludes
            // `Attention`, `Discard`, invalid tails, and non-empty skipped bytes.
            let pre_clean_fin = initial == SmpSettlement::Ended
                || (initial == SmpSettlement::Close && self.is_clean_peer_fin_without_payload());
            let post_clean_fin = !initial.skips_response()
                && (post == Some(SmpSettlement::Ended)
                    || (post == Some(SmpSettlement::Close)
                        && self.is_clean_peer_fin_without_payload()));
            if !discarded_attention_settlement && (pre_clean_fin || post_clean_fin) {
                self.smp_request.ended_cleanly = true;
            }
            self.set_known_dead();
        }
        result
    }

    /// Discards the unread rest of a response whose final packet was read
    /// ([`SmpSettlement::Discard`]).
    ///
    /// Inspects any complete-response trailing `DONE` or unapplied
    /// `attention_settlement` before clearing, retiring the shared `[MC-SMP]`
    /// connection if a fatal server error or `DONE_SRVERROR` was unread.
    #[allow(dead_code)]
    pub(crate) fn discard_unread(&mut self) {
        let fatal = self.unread_has_fatal_error();
        let eom = self.tds_read_buffer.end_of_message;
        let has_pending = self.tds_read_buffer.pending_bytes > 0;
        self.tds_read_buffer.reset_to_length(0);
        self.attention_settlement = None;
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.active_row_wire_end_col = None;
            if eom && !has_pending && smp.pending_offset == smp.pending.len() {
                smp.inbound_fatal_scanner.prefix = PrefixTokenState::ExpectToken;
                smp.inbound_fatal_scanner.prefix_dropped = false;
                smp.inbound_fatal_scanner.stop_payload_pos = None;
            }
        }
        if fatal {
            self.mark_connection_broken();
        }
    }

    /// Tokens an ATTENTION drain kept for its client that no client applied:
    /// settling the session discards them unread.
    #[allow(dead_code)]
    pub(crate) fn has_unapplied_attention_settlement(&self) -> bool {
        self.attention_settlement.is_some()
    }

    /// Before a message starts on an `[MC-SMP]` session, reads the packets
    /// still framing the previous response whose final DONE was read (otherwise
    /// their EOM would be taken for the new response). Rejects stale unframed
    /// bytes behind the previous EOM (marking the transport dead) and unread
    /// framed bytes or unapplied attention settlement tokens still buffered
    /// locally (without killing it). The send re-checks inbound queues at
    /// credit reservation and at stamping (see
    /// [`crate::connection::transport::smp::io::holds_payload_for`] for what
    /// passes unseen); a send dropped once queued does not hear a refusal at
    /// the stamp and is settled as a request that went out. An `ATTENTION`,
    /// which may cut into a response, is exempt.
    async fn frame_previous_response(&mut self, data: &[u8]) -> TdsResult<()> {
        if self.smp_request.mid_message || data.first() == Some(&(PacketType::Attention as u8)) {
            return Ok(());
        }
        if self.smp_request.response_owed {
            if !self.smp_request.response_done {
                return Err(crate::error::Error::ImplementationError(
                    "A request was sent on a MARS session still owed the previous response"
                        .to_string(),
                ));
            }
            // Cold path (previous response ended in a non-EOM packet); boxing
            // keeps `drain_unparsed` state out of every normal SMP send future.
            Box::pin(self.read_framing_tail()).await?;
        }
        if self.has_unframed_smp_bytes() {
            self.set_known_dead();
            return Err(crate::error::Error::ProtocolError(
                "Response data followed the previous response's end of message".to_string(),
            ));
        }
        if self.tds_read_buffer.get_remaining_byte_count() > 0
            || self.attention_settlement.is_some()
        {
            return Err(crate::error::Error::ImplementationError(
                "A request was sent on a MARS session with unread response data".to_string(),
            ));
        }
        Ok(())
    }

    /// Reads the packets still framing a response whose final DONE was read
    /// (`SmpSettlement::Tail`); a no-op for any other session state. Until they
    /// arrive the server counts the request as pending. Unlike
    /// [`Self::settle_smp_session`], a peer `FIN` queued behind the framing
    /// leaves the session `SmpSettlement::Ended` without failing the tail read.
    #[allow(dead_code)]
    pub(crate) async fn read_response_tail(&mut self) -> TdsResult<()> {
        if self.smp_settlement() != SmpSettlement::Tail {
            return Ok(());
        }
        self.read_framing_tail().await
    }

    /// Reads a response's framing tail within the attention timeout: the
    /// request's outcome is already known, so its own deadline does not apply.
    async fn read_framing_tail(&mut self) -> TdsResult<()> {
        let deadline = Instant::now() + Duration::from_secs(ATTENTION_TIMEOUT_SECONDS);
        let framed = self
            .drain_unparsed(deadline, UnparsedEnd::FramingTail)
            .await
            .and_then(|()| {
                if self.has_unframed_smp_bytes() {
                    Err(crate::error::Error::ProtocolError(
                        "Response data followed a response's final DONE".to_string(),
                    ))
                } else {
                    Ok(())
                }
            });
        if framed.is_err() {
            self.set_known_dead();
        }
        framed
    }

    /// Ends a partly sent message, or reads the answer to one already ended, with
    /// `EOM | IGNORE` (`MS-TDS 2.2.1.7`).
    async fn withdraw_unparsed(&mut self, deadline: Instant) -> TdsResult<()> {
        if self.smp_request.mid_message {
            // A last packet may be shorter than the packet size, so one with no
            // payload is well formed (MS-TDS 2.2.3.1.3); its PacketID is ignored
            // (2.2.3.1.5). The reset bit belongs to a first packet only.
            let terminator = PacketWriter::header_bytes(
                self.smp_request.partial_type,
                PacketWriter::PACKET_HEADER_SIZE,
                self.smp_request.partial_next_id,
                true,
                true,
                ResetConnectionMode::None,
            );
            self.send_settling(&terminator, deadline, "sending the withdrawal packet")
                .await?;
        }
        self.drain_unparsed(deadline, UnparsedEnd::Withdrawal)
            .await?;
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut()
            && let Some(disp) = smp.carrier_disposition.take()
        {
            disp.clear_inbound_for_clean_withdrawal();
        }
        Ok(())
    }

    /// Cancels a request that may still be running with ATTENTION (`MS-TDS
    /// 2.2.1.7`), whose acknowledgement ends the drain.
    async fn cancel_unparsed(&mut self, deadline: Instant) -> TdsResult<()> {
        let attention = PacketWriter::attention_header();
        self.send_settling(&attention, deadline, "sending the attention packet")
            .await?;
        self.drain_unparsed(deadline, UnparsedEnd::AttentionAck)
            .await
    }

    /// Sends a settlement's packet by `deadline`, naming `what` timed out. The
    /// deadline also bounds the frame's write: settlement sends only while a
    /// request may still be active, whose failed settlement retires the
    /// connection anyway, as the stall watchdog would.
    async fn send_settling(&mut self, data: &[u8], deadline: Instant, what: &str) -> TdsResult<()> {
        match crate::connection::mars::bounded_wait(
            self.send_smp_until(data, Some(deadline)),
            Some(deadline),
            None,
            what,
        )
        .await
        {
            Ok(Err(TimeoutError(_))) | Err(_) => Err(Self::unparsed_timeout(what)),
            Ok(sent) => sent,
        }
    }

    #[cold]
    fn unparsed_timeout(what: &str) -> crate::error::Error {
        crate::error::Error::TimeoutError(TimeoutErrorType::String(format!(
            "Timed out {what} to settle a MARS session"
        )))
    }

    /// Reads whole packets until a message ends the way `end` expects, without
    /// parsing tokens: every message the server sends ends with a 13-byte
    /// DONE-family token (`MS-TDS 2.2.7.6`), so its final bytes are enough. A
    /// withdrawal's answer, which is small, is kept whole and checked by
    /// [`answers_withdrawal`].
    ///
    /// For an ATTENTION, the unread bytes of the current packet are skipped. Its
    /// acknowledgement is a DONE-family token with ATTN and without MORE, the last
    /// token of its message (`MS-TDS 2.2.7.6`); all of its bytes arrive after the
    /// ATTENTION was sent, which no earlier ATTENTION preceded, so it is never
    /// partly read.
    pub(super) async fn drain_unparsed(
        &mut self,
        deadline: Instant,
        end: UnparsedEnd,
    ) -> TdsResult<()> {
        self.drain_unparsed_inner(deadline, end, false).await
    }

    async fn drain_unparsed_inner(
        &mut self,
        deadline: Instant,
        end: UnparsedEnd,
        eager_withdrawal_reject: bool,
    ) -> TdsResult<()> {
        /// Invalidates the transport if this drain future exits or is dropped
        /// after consuming a complete packet into local validation state
        /// (`answer`, `message_len`, or `last`), so a retry cannot accept a
        /// later EOM packet without the discarded prefix. Starts armed for
        /// [`UnparsedEnd::AckTail`]. For [`UnparsedEnd::Withdrawal`], also
        /// retires the shared connection regardless of peer-`FIN` state:
        /// SQL Server can emit connection-wide state changes (e.g., `ENVCHANGE
        /// 10` rollback and `SESSIONSTATE`, with or without `ERROR 4002`; see
        /// `docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.1.7`), and
        /// discarding unvalidated withdrawal bytes without retiring would let
        /// sibling sessions reuse invalidated state (e.g., Msg 3971).
        struct DrainUnparsedGuard<'a> {
            transport: &'a mut NetworkTransport,
            consumed_packet: bool,
            retire_on_incomplete: bool,
            completed: bool,
        }
        impl Drop for DrainUnparsedGuard<'_> {
            fn drop(&mut self) {
                if self.completed {
                    return;
                }
                let peer_closed = self
                    .transport
                    .smp_session()
                    .is_some_and(|session| session.state() != SmpSessionState::Established);
                if self.retire_on_incomplete
                    && (self.consumed_packet || peer_closed)
                    && let Some(session) = self.transport.smp_session()
                {
                    warn!(
                        sid = session.sid(),
                        "Retiring the MARS connection: an unparsed withdrawal ended \
                         before a plain DONE_ERROR was validated"
                    );
                    session.retire_connection();
                    self.transport.set_known_dead();
                } else if self.consumed_packet {
                    self.transport.set_known_dead();
                }
            }
        }

        // A withdrawal's answer is checked whole; INFO tokens and a DONE stay far
        // below this.
        const MAX_WITHDRAWAL_ANSWER: usize = 8 * 1024;
        if end != UnparsedEnd::AttentionAck && self.tds_read_buffer.get_remaining_byte_count() > 0 {
            return Err(crate::error::Error::ProtocolError(
                "A MARS session holds response data where none can be".to_string(),
            ));
        }
        let mut last = [0u8; DONE_TOKEN_LEN];
        let mut last_len = 0usize;
        if end == UnparsedEnd::AttentionAck
            && self.tds_read_buffer.buffer_length > 0
            && !self.tds_read_buffer.end_of_message
        {
            // Keep the trailing bytes of the buffered non-EOM packet so a
            // `DONE_SRVERROR` split across it and the EOM packet (or followed
            // by an empty EOM) is still recognized at EOM. On `[MC-SMP]`,
            // `inbound_fatal_scanner_found()` already tracks every dequeued
            // byte once (without read-ahead duplication) across buffer resets.
            let buffered =
                &self.tds_read_buffer.working_buffer[..self.tds_read_buffer.buffer_length];
            push_trailing_bytes(&mut last, &mut last_len, buffered);
        }
        let mut guard = DrainUnparsedGuard {
            transport: self,
            consumed_packet: end == UnparsedEnd::AckTail,
            retire_on_incomplete: end == UnparsedEnd::Withdrawal,
            completed: false,
        };
        let mut message_len = 0usize;
        let mut answer = Vec::new();
        let mut packets = 0u32;
        loop {
            if guard.transport.inbound_fatal_scanner_found() {
                if let Some(session) = guard.transport.smp_session() {
                    Self::retire_for_fatal_error(session);
                }
                return Err(crate::error::Error::ConnectionClosed(
                    "Server reported a fatal error while settling MARS session".to_string(),
                ));
            }
            // A server that keeps packets ready never parks the read, so neither
            // the timeout nor other tasks would get a turn otherwise.
            if Instant::now() >= deadline {
                return Err(Self::unparsed_timeout("reading the response"));
            }
            packets += 1;
            if packets.is_multiple_of(16) {
                tokio::task::yield_now().await;
            }
            guard.transport.tds_read_buffer.reset_to_length(0);
            let size = crate::connection::mars::bounded_wait(
                guard.transport.get_new_tds_packet_for_unparsed_drain(),
                Some(deadline),
                None,
                "reading the response",
            )
            .await
            .map_err(|_| Self::unparsed_timeout("reading the response"))??;
            guard.consumed_packet = true;
            let payload = &guard.transport.tds_read_buffer.working_buffer
                [PacketWriter::PACKET_HEADER_SIZE..size];
            message_len += payload.len();
            if end == UnparsedEnd::Withdrawal {
                if message_len > MAX_WITHDRAWAL_ANSWER {
                    return Err(crate::error::Error::ProtocolError(
                        "A withdrawn MARS request was answered with more than a DONE_ERROR"
                            .to_string(),
                    ));
                }
                answer.extend_from_slice(payload);
                if eager_withdrawal_reject && !withdrawal_prefix_valid(&answer) {
                    return Err(crate::error::Error::ProtocolError(
                        "A withdrawn MARS request was not answered with a DONE_ERROR".to_string(),
                    ));
                }
            }
            push_trailing_bytes(&mut last, &mut last_len, payload);
            // Retire immediately if the continuous `inbound_fatal_scanner`
            // observed a fatal class-20+ `ERROR` or `DONE_SRVERROR` while
            // reading this packet (even before `EOM` or when `DONE_ATTN` is
            // withheld), preserving `note_attention_acknowledged()` if this
            // packet also completed a valid `DONE(ATTN)` EOM.
            if guard.transport.inbound_fatal_scanner_found() {
                if end == UnparsedEnd::AttentionAck
                    && guard.transport.tds_read_buffer.end_of_message
                    && message_len >= DONE_TOKEN_LEN
                    && trailing_done_status(&last[..last_len]).is_some_and(|status| {
                        status.contains(DoneStatus::ATTN) && !status.contains(DoneStatus::MORE)
                    })
                {
                    guard.transport.note_attention_acknowledged();
                }
                guard.transport.mark_connection_broken();
                guard.transport.tds_read_buffer.reset_to_length(0);
                guard.completed = true;
                return Err(crate::error::Error::ConnectionClosed(
                    "Server reported a fatal error while settling MARS session".to_string(),
                ));
            }
            if !guard.transport.tds_read_buffer.end_of_message {
                continue;
            }
            if Instant::now() >= deadline {
                return Err(Self::unparsed_timeout("reading the response"));
            }
            let done = trailing_done_status(&last[..last_len]);
            let settled = match end {
                // Nothing may follow the final DONE.
                UnparsedEnd::FramingTail | UnparsedEnd::AckTail => {
                    if message_len != 0 {
                        return Err(crate::error::Error::ProtocolError(
                            "Response data followed a response's final DONE".to_string(),
                        ));
                    }
                    true
                }
                UnparsedEnd::Withdrawal => {
                    if !answers_withdrawal(&answer) {
                        return Err(crate::error::Error::ProtocolError(
                            "A withdrawn MARS request was not answered with a DONE_ERROR"
                                .to_string(),
                        ));
                    }
                    true
                }
                UnparsedEnd::AttentionAck => {
                    // Require all 13 bytes of DONE(ATTN) to arrive after the
                    // ATTENTION was sent so bytes seeded from the skipped
                    // pre-ATTENTION packet cannot spoof an acknowledgement.
                    let acked = message_len >= DONE_TOKEN_LEN
                        && done.is_some_and(|status| {
                            status.contains(DoneStatus::ATTN) && !status.contains(DoneStatus::MORE)
                        });
                    if done.is_some_and(|status| status.contains(DoneStatus::SERVER_ERROR)) {
                        if acked {
                            guard.transport.note_attention_acknowledged();
                        }
                        // SQL Server breaks the whole MARS connection on
                        // `DONE_SRVERROR` (`docs/protocols/spec-ambiguities.md`,
                        // `MS-TDS 2.2.7.6`), so retire it immediately instead of
                        // waiting for an ack or pipe close.
                        guard.transport.mark_connection_broken();
                        guard.transport.tds_read_buffer.reset_to_length(0);
                        guard.completed = true;
                        return Err(crate::error::Error::ConnectionClosed(
                            "Server reported DONE_SRVERROR while settling MARS session".to_string(),
                        ));
                    }
                    acked
                }
            };
            if settled {
                if end == UnparsedEnd::AttentionAck {
                    guard.transport.note_attention_acknowledged();
                }
                let has_pending = guard.transport.tds_read_buffer.pending_bytes > 0;
                guard.transport.tds_read_buffer.reset_to_length(0);
                if let Some(TransportIo::Smp(smp)) = guard.transport.stream.as_mut() {
                    smp.active_row_wire_end_col = None;
                    if !has_pending && smp.pending_offset == smp.pending.len() {
                        smp.inbound_fatal_scanner.prefix = PrefixTokenState::ExpectToken;
                        smp.inbound_fatal_scanner.prefix_dropped = false;
                        smp.inbound_fatal_scanner.stop_payload_pos = None;
                    }
                }
                guard.completed = true;
                return Ok(());
            }
            last_len = 0;
            message_len = 0;
        }
    }

    #[inline(never)]
    pub(super) async fn get_new_tds_packet_smp(&mut self) -> TdsResult<usize> {
        self.get_new_tds_packet_smp_inner(false).await
    }

    /// Reads one TDS packet for an unparsed settlement drain. Unlike parsed
    /// token reads (which wait for the rest of a split packet so the caller
    /// receives the full SQL `ErrorToken`), an unparsed drain retires the
    /// shared connection immediately once `inbound_fatal_scanner` has latched a
    /// class-20+ `ERROR` or `DONE_SRVERROR`, even if the remaining packet tail
    /// stalls.
    async fn get_new_tds_packet_for_unparsed_drain(&mut self) -> TdsResult<usize> {
        if matches!(self.stream, Some(TransportIo::Smp(_))) {
            self.get_new_tds_packet_smp_inner(true).await
        } else {
            self.get_new_tds_packet().await
        }
    }

    #[inline(never)]
    async fn get_new_tds_packet_smp_inner(
        &mut self,
        retire_on_pending_fatal: bool,
    ) -> TdsResult<usize> {
        // One outer `poll_fn` gives each poll of this future a single shared
        // `MAX_INLINE_FRAMES` budget via `poll_new_tds_packet`, and parks any
        // partial packet on `Pending` so dropping mid-packet loses nothing.
        let mut read_wait = SmpReadWait::default();
        poll_fn(|cx| match self.poll_new_tds_packet(cx, true) {
            Ok(Some(packet_size)) => Poll::Ready(Ok(packet_size)),
            Ok(None) => {
                if let Some(TransportIo::Smp(smp)) = self.stream.as_ref() {
                    if retire_on_pending_fatal && smp.inbound_fatal_scanner.found {
                        smp.session.end_read_wait();
                        Self::retire_for_fatal_error(&smp.session);
                        return Poll::Ready(Err(crate::error::Error::ConnectionClosed(
                            "Server reported a fatal error while settling MARS session".to_string(),
                        )));
                    }
                    read_wait.arm(&smp.session);
                }
                Poll::Pending
            }
            Err(error) => Poll::Ready(Err(error)),
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tabular_packet(payload: &[u8], end_of_message: bool) -> Vec<u8> {
        let len = u16::try_from(PacketWriter::PACKET_HEADER_SIZE + payload.len())
            .expect("test packet length fits u16")
            .to_be_bytes();
        let mut pkt = vec![
            PacketType::TabularResult as u8,
            u8::from(end_of_message),
            len[0],
            len[1],
            0,
            0,
            1,
            0,
        ];
        pkt.extend_from_slice(payload);
        pkt
    }

    fn done_bytes(status: u16) -> [u8; DONE_TOKEN_LEN] {
        let [lo, hi] = status.to_le_bytes();
        [TokenType::Done as u8, lo, hi, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    }

    #[test]
    fn unframed_scanner_reassembles_split_header_and_multi_chunk_packets() {
        let srverr_pkt = tabular_packet(&[b"x".as_slice(), &done_bytes(0x0102)].concat(), true);
        let err_pkt = tabular_packet(&[b"x".as_slice(), &done_bytes(0x0002)].concat(), true);

        for split in 1..PacketWriter::PACKET_HEADER_SIZE {
            let mut scanner = UnframedTdsServerErrorScanner::new(&[]);
            scanner.feed(&srverr_pkt[..split]);
            assert!(!scanner.found && !scanner.malformed, "pre-split={split}");
            scanner.feed(&srverr_pkt[split..]);
            assert!(scanner.found && !scanner.malformed, "srverr split={split}");

            let mut control = UnframedTdsServerErrorScanner::new(&[]);
            control.feed(&err_pkt[..split]);
            control.feed(&err_pkt[split..]);
            assert!(
                !control.found && !control.malformed,
                "control split={split}"
            );
        }

        // 1-byte-at-a-time streaming across a two-packet (non-EOM + EOM) message.
        let srverr = done_bytes(0x0102);
        let multi_pkt = [
            tabular_packet(&[b"row".as_slice(), &srverr[..5]].concat(), false),
            tabular_packet(&srverr[5..], true),
        ]
        .concat();
        let mut scanner = UnframedTdsServerErrorScanner::new(&[]);
        for byte in multi_pkt.chunks(1) {
            scanner.feed(byte);
        }
        assert!(scanner.found && !scanner.malformed);
    }

    #[test]
    fn unframed_scanner_ignores_flag_like_tail_on_non_final_packet() {
        let srverr = done_bytes(0x0102);
        let err = done_bytes(0x0002);
        let non_final_with_flag = tabular_packet(&[b"row".as_slice(), &srverr].concat(), false);
        let clean_eom = tabular_packet(&[b"more".as_slice(), &err].concat(), true);

        // Non-final packet alone ending in DONE(SRVERROR)-shaped row bytes.
        let mut scanner = UnframedTdsServerErrorScanner::new(&[]);
        scanner.feed(&non_final_with_flag);
        assert!(!scanner.found && !scanner.malformed);

        // Followed by a clean EOM packet: still must not fire.
        scanner.feed(&clean_eom);
        assert!(!scanner.found && !scanner.malformed);

        // Control: followed by an empty EOM packet, those same bytes ARE the
        // message's final DONE and must set `found`.
        let mut empty_eom_scanner = UnframedTdsServerErrorScanner::new(&[]);
        empty_eom_scanner.feed(&non_final_with_flag);
        empty_eom_scanner.feed(&tabular_packet(&[], true));
        assert!(empty_eom_scanner.found && !empty_eom_scanner.malformed);
    }

    #[test]
    fn unframed_scanner_finds_flag_in_second_message_and_resets_tail_at_eom() {
        let srverr = done_bytes(0x0102);
        let healthy = tabular_packet(&[b"ok".as_slice(), &done_bytes(0x0000)].concat(), true);
        let fatal = tabular_packet(&[b"err".as_slice(), &srverr].concat(), true);

        // Healthy first EOM message followed by fatal second EOM message (one
        // chunk, and also split inside the second message's header).
        let combined = [&healthy[..], &fatal[..]].concat();
        let mut scanner = UnframedTdsServerErrorScanner::new(&[]);
        scanner.feed(&combined);
        assert!(scanner.found && !scanner.malformed);

        let split_in_second_header = healthy.len() + 3;
        let mut split_scanner = UnframedTdsServerErrorScanner::new(&[]);
        split_scanner.feed(&combined[..split_in_second_header]);
        assert!(!split_scanner.found && !split_scanner.malformed);
        split_scanner.feed(&combined[split_in_second_header..]);
        assert!(split_scanner.found && !split_scanner.malformed);

        // Cross-EOM tail reset: first EOM message ends with the opening 5 bytes
        // of DONE(SRVERROR) and the second EOM message holds only the trailing
        // 8 zero bytes. `check_eom` must clear `last_len` so bytes cannot merge
        // across message boundaries into a fake DONE(SRVERROR).
        let msg1 = tabular_packet(&srverr[..5], true);
        let msg2 = tabular_packet(&srverr[5..], true);
        let mut reset_scanner = UnframedTdsServerErrorScanner::new(&[]);
        reset_scanner.feed(&msg1);
        reset_scanner.feed(&msg2);
        assert!(!reset_scanner.found && !reset_scanner.malformed);
    }

    #[test]
    fn unframed_scanner_rejects_short_and_empty_non_eom_headers() {
        let trailing_fatal = tabular_packet(&done_bytes(0x0102), true);
        let cases: [(&str, [u8; PacketWriter::PACKET_HEADER_SIZE]); 5] = [
            ("len 0 EOM", [0x04, 0x01, 0x00, 0x00, 0, 0, 1, 0]),
            ("len 1 EOM", [0x04, 0x01, 0x00, 0x01, 0, 0, 1, 0]),
            ("len 7 EOM", [0x04, 0x01, 0x00, 0x07, 0, 0, 1, 0]),
            ("len 8 non-EOM", [0x04, 0x00, 0x00, 0x08, 0, 0, 1, 0]),
            ("non-tabular type", [0x01, 0x01, 0x00, 0x08, 0, 0, 1, 0]),
        ];

        for (label, bad_header) in cases {
            let wire = [&bad_header[..], &trailing_fatal[..]].concat();

            let mut scanner = UnframedTdsServerErrorScanner::new(&[]);
            scanner.feed(&wire);
            assert!(
                scanner.malformed && !scanner.found,
                "{label} (single chunk): malformed={} found={}",
                scanner.malformed,
                scanner.found
            );

            let mut split_scanner = UnframedTdsServerErrorScanner::new(&[]);
            split_scanner.feed(&wire[..4]);
            split_scanner.feed(&wire[4..]);
            assert!(
                split_scanner.malformed && !split_scanner.found,
                "{label} (split header): malformed={} found={}",
                split_scanner.malformed,
                split_scanner.found
            );
        }
    }
}
