// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

use tracing::error;

use mssql_tds::connection::tds_client::{PreparedStatement, StatementId};
use mssql_tds::core::CancelHandle;
use mssql_tds::error::Error as TdsError;

use super::dbc::DbcState;
use super::desc::{DescHandle, DescHeader, DescKind, DescRecord, DescState};
use super::wire::WireLease;
use super::{DbcHandle, HandleType, HasObjectType, free_handle, handle_from_raw, handle_to_raw};
use crate::api::odbc_types::{
    self, SQL_DESC_ALLOC_AUTO, SqlHandle, SqlInteger, SqlLen, SqlPointer, SqlSmallInt, SqlULen,
    SqlUSmallInt,
};
use crate::api::set_desc_field::datetime_interval_code_for;
use crate::conversion::client_encoding::ClientEncoding;
use crate::conversion::fetch_convert::TextOutput;
use crate::conversion::param_convert::{DaeLengthLimit, DaeTranscode};
use crate::error::{DiagRecord, DiagRecords, HasDiagnostics};
use crate::handles::desc::UdtNames;
use crate::params::{BoundParam, ParamSnapshot};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::datatypes::sql_string::{ResolvedDecoder, ResolvedEncoding};
use mssql_tds::datatypes::sqldatatypes::TdsDataType;
use mssql_tds::message::parameters::rpc_parameters::RpcParameter;
use mssql_tds::query::metadata::{ColumnMetadata, PlpEncoding};
use mssql_tds::query::result::ReturnValue;
use mssql_tds::token::tokens::SqlCollation;

/// State for a PLP column being streamed across repeated SQLGetData calls.
pub(crate) struct ActivePlpStream {
    /// 1-based column ordinal being streamed.
    pub(crate) column: usize,
    /// Wire encoding of the PLP column.
    pub(crate) encoding: PlpEncoding,
    /// Trailing odd wire byte from the previous read, awaiting its pair. Only
    /// used on the UTF-16LE -> client bytes (`nvarchar(max)` -> `SQL_C_CHAR`) path,
    /// where a chunk boundary can fall between the two bytes of a code unit.
    pub(crate) pending_byte: Option<u8>,
    /// High surrogate whose low half lands in the next chunk. Held back so the
    /// pair is transcoded together instead of each half becoming U+FFFD.
    pub(crate) pending_high_surrogate: Option<u16>,
    /// Converted native client output that did not fit, but a continuation
    /// also moves pending UTF-16 units here so either text target can drain
    /// their bytes verbatim, including a byte split after a target switch.
    pub(crate) pending_bytes: Vec<u8>,
    /// The carry is raw UTF-16LE rather than UTF-8. An odd length means its
    /// first byte is the remainder of a partially delivered code unit.
    /// Character reads drain old carry before decoding new wire input, so
    /// this tag covers the entire byte buffer.
    pub(crate) pending_bytes_utf16: bool,
    pub(crate) pending_bytes_encoding: ClientEncoding,
    /// Substitution byte ranges relative to the undelivered converted carry.
    pub(crate) pending_loss_ranges: Vec<std::ops::Range<usize>>,
    /// Original UTF-8 chunk and delivered client-byte offset for native carry.
    /// Retained only while converted output remains, to locate typed-switch boundaries.
    pub(crate) pending_narrow_source: Option<(Vec<u8>, usize)>,
    /// Where text is encoded for the client before it replaces its UTF-8 in
    /// `pending_bytes`; a released `pending_narrow_source` returns here.
    pub(crate) encode_scratch: Vec<u8>,
    /// Narrow wire encoding resolved from the column's collation (or UTF-8 for
    /// `json`, which carries none), or `None` when the column is not narrow
    /// text. This is a property of the *column*, so a target type that arrives
    /// only on a continuation call still finds it — unlike a decoder built from
    /// the first call's target, which would leave a `SQL_C_BINARY`-first stream
    /// unable to convert later.
    pub(crate) narrow_encoding: Option<ResolvedEncoding>,
    /// The wire bytes are already in the client's code page, so `SQL_C_CHAR`
    /// copies them without decoding. Resolved when the stream opens.
    pub(crate) narrow_verbatim: bool,
    /// Incremental decoder over `narrow_encoding`, built by
    /// [`Self::ensure_narrow_decoder`] the first time a target actually needs to
    /// convert. Serves both directions: to UTF-16LE for `SQL_C_WCHAR`
    /// (`varchar(max)`/`json`) and to UTF-8 for `SQL_C_CHAR` under a non-UTF-8
    /// collation (AB#47566). SQLGetData completes any partial source character
    /// before returning, so a later target switch cannot strand decoder input.
    ///
    /// A decoder rather than a byte carry because the column's codepage can be
    /// multi-byte (`lcid_to_encoding` reaches SHIFT_JIS, GBK, BIG5, EUC-KR and
    /// UTF-8), so a chunk boundary can split one character across two reads.
    /// `encoding_rs::Decoder` already holds that partial sequence internally,
    /// which keeps the boundary rule in one place instead of one per codepage.
    pub(crate) narrow_decoder: Option<ResolvedDecoder>,
    /// A retired stream's decoder, rebuilt for `narrow_encoding` when this
    /// stream first needs one so its heap storage is reused.
    idle_decoder: Option<ResolvedDecoder>,
    /// Whether the narrow decoder has received the final end-of-stream signal.
    /// Converted output may still need later calls to drain after finalization.
    pub(crate) narrow_decoder_finished: bool,
    /// Code units already decoded on a previous call that did not fit the
    /// caller's buffer, delivered before any further wire bytes.
    ///
    /// The decoder writes into a scratch area sized for its own needs rather
    /// than the caller's, because some decoders refuse to emit anything with
    /// less than two units of room (`encoding_rs::GBK` returns `OutputFull`
    /// having consumed nothing). Holding the surplus here lets a caller ask for
    /// one character at a time without stalling the stream.
    pub(crate) pending_units: Vec<u16>,
    /// Raw bytes awaiting delivery: async read-ahead or replayed character
    /// lookahead. Later reads consume these without entering the runtime again.
    prefetched_wire: Vec<u8>,
    prefetched_offset: usize,
    prefetched_total_read_before: usize,
    prefetched_known_total: Option<u64>,
    prefetched_reached_end: bool,
    prefetch_error: Option<Box<TdsError>>,
}

/// Materialized values from a single-row fetch that remain available to
/// subsequent `SQLGetData` calls.
#[derive(Debug)]
pub(crate) struct BufferedGetDataRow {
    pub(crate) values: Vec<Option<ColumnValues>>,
    pub(crate) variant_bases: Vec<Option<TdsDataType>>,
    /// Number of leading value slots already discarded or delivered.
    pub(crate) consumed: usize,
    /// The TDS cursor still owns deferred columns after the captured prefix.
    pub(crate) wire_deferred: bool,
    /// `SQLFetch` already peeked past this complete row and parked the next row
    /// (`Ok(true)`), so `finish_get_data` does not need to claim the wire to
    /// peek again.
    pub(crate) next_row_parked: bool,
}

#[derive(Debug)]
pub(crate) struct CapturedPlpWire {
    pub(crate) column: usize,
    pub(crate) bytes: Vec<u8>,
    /// Wire-byte position, independent of the decoded text's offset.
    pub(crate) offset: usize,
    /// Unit of `partial_text_offset` for the decoded retry value.
    pub(crate) text_target: Option<SqlSmallInt>,
}

/// The most a statement keeps of any one buffer its PLP streams leave behind,
/// so a value read through a huge application buffer is not held for the
/// statement's lifetime.
const MAX_RETAINED_PLP_BUFFER_BYTES: usize = 64 * 1024;

/// Empties `buffer` for reuse, or frees it if it outgrew what is retained.
fn recycled<T>(mut buffer: Vec<T>) -> Vec<T> {
    buffer.clear();
    if buffer.capacity().saturating_mul(size_of::<T>()) > MAX_RETAINED_PLP_BUFFER_BYTES {
        Vec::new()
    } else {
        buffer
    }
}

/// The allocations a retired PLP stream leaves for the statement's next one:
/// emptied buffers and a decoder that is rebuilt before it is used again, so
/// no carry, source, decoder, or read-ahead state survives.
#[derive(Default)]
pub(crate) struct PlpStreamStorage {
    pending_bytes: Vec<u8>,
    pending_units: Vec<u16>,
    pending_loss_ranges: Vec<std::ops::Range<usize>>,
    encode_scratch: Vec<u8>,
    prefetched_wire: Vec<u8>,
    decoder: Option<ResolvedDecoder>,
}

impl std::fmt::Debug for PlpStreamStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlpStreamStorage")
            .field("pending_bytes", &self.pending_bytes.capacity())
            .field("pending_units", &self.pending_units.capacity())
            .field("pending_loss_ranges", &self.pending_loss_ranges.capacity())
            .field("encode_scratch", &self.encode_scratch.capacity())
            .field("prefetched_wire", &self.prefetched_wire.capacity())
            .field("decoder", &self.decoder.is_some())
            .finish()
    }
}

impl ActivePlpStream {
    #[cfg(test)]
    pub(crate) fn new(
        column: usize,
        encoding: PlpEncoding,
        narrow_encoding: Option<ResolvedEncoding>,
    ) -> Self {
        Self::with_storage(
            column,
            encoding,
            narrow_encoding,
            PlpStreamStorage::default(),
        )
    }

    /// Opens a stream for `column` over `storage`. Every carry field starts
    /// empty, so a call site names only what identifies the stream — and a
    /// carry field added later cannot break an initializer written in parallel.
    fn with_storage(
        column: usize,
        encoding: PlpEncoding,
        narrow_encoding: Option<ResolvedEncoding>,
        storage: PlpStreamStorage,
    ) -> Self {
        let PlpStreamStorage {
            pending_bytes,
            pending_units,
            pending_loss_ranges,
            encode_scratch,
            prefetched_wire,
            decoder,
        } = storage;
        Self {
            column,
            encoding,
            pending_byte: None,
            pending_high_surrogate: None,
            pending_bytes,
            pending_bytes_utf16: false,
            pending_bytes_encoding: ClientEncoding::UTF8,
            pending_loss_ranges,
            pending_narrow_source: None,
            encode_scratch,
            narrow_encoding,
            narrow_verbatim: false,
            narrow_decoder: None,
            idle_decoder: decoder,
            narrow_decoder_finished: false,
            pending_units,
            prefetched_wire,
            prefetched_offset: 0,
            prefetched_total_read_before: 0,
            prefetched_known_total: None,
            prefetched_reached_end: false,
            prefetch_error: None,
        }
    }

    /// Empties this stream's allocations for the next stream.
    fn into_storage(mut self) -> PlpStreamStorage {
        let prefetched_wire = self.take_prefetch_buffer();
        self.release_narrow_source();
        PlpStreamStorage {
            pending_bytes: recycled(self.pending_bytes),
            pending_units: recycled(self.pending_units),
            pending_loss_ranges: recycled(self.pending_loss_ranges),
            encode_scratch: recycled(self.encode_scratch),
            prefetched_wire: recycled(prefetched_wire),
            decoder: self.narrow_decoder.or(self.idle_decoder),
        }
    }

    pub(crate) fn drain_pending_bytes(&mut self, count: usize) -> bool {
        let loss = self
            .pending_loss_ranges
            .iter()
            .any(|range| range.start < count);
        self.pending_loss_ranges.retain_mut(|range| {
            if range.end <= count {
                return false;
            }
            range.start = range.start.saturating_sub(count);
            range.end -= count;
            true
        });
        self.pending_bytes.drain(..count);
        if self.pending_bytes.is_empty() {
            self.release_narrow_source();
        } else if let Some((_, offset)) = self.pending_narrow_source.as_mut() {
            *offset = offset.saturating_add(count);
        }
        loss
    }

    /// Forgets the retained narrow source, keeping its allocation for the
    /// next client encoding.
    pub(crate) fn release_narrow_source(&mut self) {
        if let Some((mut source, _)) = self.pending_narrow_source.take()
            && source.capacity() > self.encode_scratch.capacity()
        {
            source.clear();
            self.encode_scratch = source;
        }
    }

    /// Builds the narrow decoder if this column has an encoding and no decoder
    /// yet, so a caller can then take it by field alongside the carry buffers.
    ///
    /// Deferred to first use rather than built in `new` because the first
    /// `SQLGetData` on a column may ask for `SQL_C_BINARY`, which needs no
    /// decoder; a later call on the same stream may still ask for `SQL_C_CHAR`,
    /// which does.
    pub(crate) fn ensure_narrow_decoder(&mut self) {
        if self.narrow_decoder.is_none()
            && let Some(encoding) = self.narrow_encoding
        {
            self.narrow_decoder = Some(match self.idle_decoder.take() {
                Some(mut decoder) => {
                    decoder.restart_without_bom_handling(encoding);
                    decoder
                }
                None => encoding.new_decoder_without_bom_handling(),
            });
            self.narrow_decoder_finished = false;
        }
    }

    /// Abandons the narrow decoder's state; the next conversion starts a new
    /// decoder over its storage.
    pub(crate) fn discard_narrow_decoder(&mut self) {
        if let Some(decoder) = self.narrow_decoder.take() {
            self.idle_decoder = Some(decoder);
        }
    }

    /// Stores a PLP read-ahead result for delivery by later application calls,
    /// returning the emptied buffer it replaces for the next read-ahead.
    ///
    /// Only the first `read` bytes of `bytes` are retained.
    pub(crate) fn set_prefetched_wire(
        &mut self,
        mut bytes: Vec<u8>,
        read: usize,
        total_read_before: usize,
        known_total: Option<u64>,
        reached_end: bool,
    ) -> Vec<u8> {
        bytes.truncate(read);
        let mut replaced = std::mem::replace(&mut self.prefetched_wire, bytes);
        replaced.clear();
        self.prefetched_offset = 0;
        self.prefetched_total_read_before = total_read_before;
        self.prefetched_known_total = known_total;
        self.prefetched_reached_end = reached_end;
        replaced
    }

    /// Returns lookahead for a new source character to the raw stream.
    pub(crate) fn restore_source_prefix(
        &mut self,
        bytes: &[u8],
        total_read: usize,
        known_total: Option<u64>,
        reached_end: bool,
    ) {
        self.prefetched_wire.drain(..self.prefetched_offset);
        if self.prefetched_wire.is_empty() {
            self.prefetched_reached_end = reached_end;
        }
        self.prefetched_wire.splice(..0, bytes.iter().copied());
        self.prefetched_offset = 0;
        self.prefetched_total_read_before = total_read.saturating_sub(bytes.len());
        self.prefetched_known_total = known_total;
    }

    /// Copies the next prefetched PLP bytes into `out`.
    ///
    /// Returns `(bytes_read, reached_end, known_total, total_read)`, where
    /// `total_read` includes all wire payload consumed through this copy.
    pub(crate) fn read_prefetched_wire(
        &mut self,
        out: &mut [u8],
    ) -> Option<(usize, bool, Option<u64>, usize)> {
        let remaining = self
            .prefetched_wire
            .len()
            .saturating_sub(self.prefetched_offset);
        if remaining == 0 {
            // Conversion overflow can outlive the final wire chunk. Preserve
            // EOF while that output is drained instead of resuming the client.
            return self.prefetched_reached_end.then_some((
                0,
                true,
                self.prefetched_known_total,
                self.prefetched_total_read_before
                    .saturating_add(self.prefetched_offset),
            ));
        }

        let read = remaining.min(out.len());
        let end = self.prefetched_offset.saturating_add(read);
        let source = self.prefetched_wire.get(self.prefetched_offset..end)?;
        let target = out.get_mut(..read)?;
        target.copy_from_slice(source);
        self.prefetched_offset = end;

        let reached_end =
            self.prefetched_reached_end && self.prefetched_offset == self.prefetched_wire.len();
        Some((
            read,
            reached_end,
            self.prefetched_known_total,
            self.prefetched_total_read_before
                .saturating_add(self.prefetched_offset),
        ))
    }

    /// Clears the prefetch bookkeeping and returns its allocation for reuse.
    pub(crate) fn take_prefetch_buffer(&mut self) -> Vec<u8> {
        self.prefetched_offset = 0;
        self.prefetched_total_read_before = 0;
        self.prefetched_known_total = None;
        self.prefetched_reached_end = false;
        let mut buffer = std::mem::take(&mut self.prefetched_wire);
        buffer.clear();
        buffer
    }

    /// Defers a read-ahead failure until the application's next PLP read.
    pub(crate) fn set_prefetch_error(&mut self, error: TdsError) {
        self.prefetch_error = Some(Box::new(error));
    }

    /// Takes the deferred read-ahead failure for one-time delivery.
    pub(crate) fn take_prefetch_error(&mut self) -> Option<TdsError> {
        self.prefetch_error.take().map(|error| *error)
    }
}

impl std::fmt::Debug for ActivePlpStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `encoding_rs::Decoder` is not Debug; report whether one is active.
        f.debug_struct("ActivePlpStream")
            .field("column", &self.column)
            .field("encoding", &self.encoding)
            .field("pending_byte", &self.pending_byte)
            .field("pending_high_surrogate", &self.pending_high_surrogate)
            .field("pending_bytes", &self.pending_bytes.len())
            .field("narrow_verbatim", &self.narrow_verbatim)
            .field("narrow_decoder", &self.narrow_decoder.is_some())
            .field("narrow_decoder_finished", &self.narrow_decoder_finished)
            .field("pending_units", &self.pending_units.len())
            .field(
                "prefetched_wire_remaining",
                &self
                    .prefetched_wire
                    .len()
                    .saturating_sub(self.prefetched_offset),
            )
            .field("prefetch_error", &self.prefetch_error.is_some())
            .finish()
    }
}

/// An application buffer bound to a result-set column by `SQLBindCol`.
///
/// The pointers belong to the application, which must keep them valid until it
/// unbinds the column, rebinds it, or frees the statement. They are written
/// only during a bound fetch, never at bind time.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ColumnBinding {
    /// 1-based column number, as passed to `SQLBindCol`.
    pub(crate) column_number: SqlUSmallInt,
    /// The requested `SQL_C_*` target type.
    pub(crate) target_type: SqlSmallInt,
    /// Start of the application's buffer, or of its array when the rowset holds
    /// more than one row.
    pub(crate) target_value_ptr: SqlPointer,
    /// Capacity of one element of `target_value_ptr`, in bytes.
    pub(crate) buffer_length: SqlLen,
    /// Receives the NULL indicator for each row, or null if the application
    /// does not want one. Independent of `octet_length_ptr` per the ODBC
    /// "Deferred Fields" spec, though `SQLBindCol` writes the same pointer to
    /// both — see [`Self::write_to_record`].
    pub(crate) strlen_or_ind_ptr: *mut SqlLen,
    /// Receives the returned data's length for each row, or null if the
    /// application does not want length information for this column
    /// (`SQL_DESC_OCTET_LENGTH_PTR`).
    pub(crate) octet_length_ptr: *mut SqlLen,
}

impl ColumnBinding {
    /// Writes this binding's fields into `record`, the ARD shape `SQLBindCol`
    /// leaves behind (AB#47437: the ARD is the storage `SQLBindCol` and
    /// `SQLSetDescFieldW` share, not a separate copy). `SQL_DESC_INDICATOR_PTR`
    /// and `SQL_DESC_OCTET_LENGTH_PTR` both receive the same pointer here —
    /// `SQLBindCol`'s one `StrLen_or_Ind` argument feeds both descriptor
    /// fields at once — but they stay two independent fields on the record,
    /// since `SQLSetDescFieldW`/`SQLSetDescRec` can set them to different
    /// buffers.
    pub(crate) fn write_to_record(&self, record: &mut DescRecord) {
        record.concise_type = self.target_type;
        record.datetime_interval_code = datetime_interval_code_for(self.target_type);
        record.reset_app_type_defaults(self.target_type);
        record.data_ptr = self.target_value_ptr;
        record.octet_length = self.buffer_length;
        record.indicator_ptr = self.strlen_or_ind_ptr as SqlPointer;
        record.octet_length_ptr = self.octet_length_ptr as SqlPointer;
    }

    /// Reconstructs the binding an ARD record represents, or `None` when
    /// `SQL_DESC_DATA_PTR` is null — this driver's convention (mirroring
    /// `SQLBindCol`'s own null-pointer-unbinds rule) for "no binding here",
    /// whether the record was never touched, was explicitly unbound, or was
    /// grown by a `SQL_DESC_COUNT` write that never supplied a data pointer.
    pub(crate) fn from_record(column_number: SqlUSmallInt, record: &DescRecord) -> Option<Self> {
        if record.data_ptr.is_null() {
            return None;
        }
        Some(Self {
            column_number,
            target_type: record.concise_type,
            target_value_ptr: record.data_ptr,
            buffer_length: record.octet_length,
            strlen_or_ind_ptr: record.indicator_ptr as *mut SqlLen,
            octet_length_ptr: record.octet_length_ptr as *mut SqlLen,
        })
    }

    /// Every currently-bound column in `ard_state`'s records, in column-number
    /// order — the fetch loop's input, derived fresh from the ARD each fetch
    /// rather than cached, so a descriptor-field bind and a `SQLBindCol` bind
    /// are indistinguishable to it.
    pub(crate) fn read_from_ard_state(ard_state: &DescState, bindings: &mut Vec<Self>) {
        bindings.clear();
        bindings.reserve(ard_state.records.len());
        bindings.extend(
            ard_state
                .records
                .iter()
                .enumerate()
                .filter_map(|(i, record)| {
                    let column_number = SqlUSmallInt::try_from(i + 1).ok()?;
                    Self::from_record(column_number, record)
                }),
        );
    }

    #[cfg(test)]
    pub(crate) fn all_from_ard_state(ard_state: &DescState) -> Vec<Self> {
        let mut bindings = Vec::new();
        Self::read_from_ard_state(ard_state, &mut bindings);
        bindings
    }
}

pub(crate) const STMT_STATE_EXEC_STARTED: u32 = 0x0000_0100;
pub(crate) const STMT_STATE_PREPARED: u32 = 0x0000_0200;
pub(crate) const STMT_STATE_CURSOR_OPEN: u32 = 0x0000_0800;
pub(crate) const STMT_STATE_EXEC_CONTEXT: u32 = 0x0000_1000;
/// A block fetch is between taking its snapshot of the bindings and finishing
/// its writes. The fetch cannot hold the statement mutex across network I/O, so
/// this is what stops a concurrent rebind from freeing a buffer the fill loop is
/// still writing through: the mutating entry points refuse while it is set.
pub(crate) const STMT_STATE_FETCH_IN_PROGRESS: u32 = 0x0000_2000;

/// Largest storage kept as a column seed: twice the longest non-PLP value
/// (8000 bytes), allowing for `Vec` growth.
const MAX_SEED_CAPACITY: usize = 16 * 1024;

/// Statement handle
///
/// Created by `SQLAllocHandle(SQL_HANDLE_STMT, hdbc, ...)`.
#[derive(Debug)]
pub(crate) struct StmtHandle {
    pub(crate) trace: Option<std::sync::Arc<mssql_tds::trace_context::StatementTrace>>,
    pub(crate) object_type: HandleType,
    /// Back-pointer to the parent DBC handle. Stored as opaque pointer because
    /// the DBC owns the STMT's lifetime, not the other way around.
    /// Mirrors msodbcsql's statement→connection back-pointer.
    pub(crate) parent_dbc: *mut c_void,
    /// Independently writable by SQLSetConnectAttr without locking child statements.
    pub(crate) max_length: AtomicUsize,
    /// The four automatically-allocated implicit descriptors (ARD/APD/IRD/IPD),
    /// the permanent implicit allocations (cf. msodbcsql's embedded `lpstmt->ARD`
    /// / `cmdp.APD`, `sqlcfunc.cpp`). Set once in `new()`, freed in `Drop`, never
    /// reassigned — hence sound as plain fields outside `inner`, same set-once
    /// rationale as `parent_dbc`. These are NOT the mutable *active* ARD/APD
    /// association `SQLSetStmtAttr(SQL_ATTR_APP_ROW_DESC / APP_PARAM_DESC)`
    /// swaps (msodbcsql's separate `pARD`/`pAPD`) — that association lives in
    /// `StmtState::active_ard`/`active_apd` behind `inner`, since concurrent
    /// set/get would otherwise race. A `None` active slot means "use the
    /// implicit descriptor here"; `Some(explicit_desc)` means an explicitly
    /// allocated descriptor has been associated instead. IRD/IPD are never
    /// swappable, so they have no `active_*` counterpart.
    pub(crate) ard: *mut c_void,
    pub(crate) apd: *mut c_void,
    pub(crate) ird: *mut c_void,
    pub(crate) ipd: *mut c_void,
    /// Independent of `inner` so SQLCancel never waits for the executing call.
    /// Replaced under the execution claim; retained for the whole batch lifetime.
    cancel: Mutex<StatementCancellation>,
    /// Serializes PARAM_FOCUS changes with parameter routing and descriptor writes.
    pub(crate) param_focus_gate: Mutex<()>,
    // Zero admits an untraced call without locking; NOTIFY reserves the slow path.
    operation_state: AtomicU8,
    operation_finished: Condvar,
    pub(crate) inner: Mutex<StmtState>,
}

/// Mutable state within a statement handle, protected by `inner`.
#[derive(Debug)]
pub(crate) struct StmtState {
    pub(crate) diag_records: DiagRecords,
    /// Empty storage reused for a fresh ARD snapshot, not cached bindings.
    pub(crate) fetch_bindings: Vec<ColumnBinding>,
    pub(crate) text_output: TextOutput,
    /// Column metadata from the most recent execution.
    pub(crate) column_metadata: Vec<ColumnMetadata>,
    /// Advances whenever `column_metadata` is replaced or cleared, so a value
    /// read for one result set without the lock is not applied to the next.
    pub(crate) result_generation: u64,
    /// UTF-16 column names built once when result metadata changes.
    pub(crate) column_names_utf16: Vec<Vec<u16>>,
    /// Whether any column in `column_metadata` has wire type `TdsDataType::Json`.
    pub(crate) has_json_columns: bool,
    /// Reused by bounded PLP read-ahead so each MAX value does not allocate a
    /// fresh carry buffer.
    pub(crate) plp_prefetch_scratch: Vec<u8>,
    /// Buffers bound PLP delivery reuses across fetches; out of the statement
    /// while a fetch uses them.
    pub(crate) bound_plp: Option<Box<crate::api::fetch_scroll::BoundPlpStorage>>,
    /// What the last retired PLP stream left for the next one.
    pub(crate) plp_storage: PlpStreamStorage,
    /// Wire bytes for a `SQLGetData` PLP read too large for the stack, leased
    /// for the read and returned once it is converted.
    pub(crate) plp_read_scratch: Vec<u8>,
    /// Set once a fetch has confirmed — possibly by peeking one token past
    /// the row it just delivered — that no further rows exist for the
    /// current cursor. Distinct from `STMT_STATE_CURSOR_OPEN`, which stays
    /// set until an explicit close: this only means a later
    /// `SQLFetch`/`SQLFetchScroll` can report `SQL_NO_DATA` without needing
    /// the connection (another statement may have claimed it in the
    /// meantime — the answer is already known and needs no more wire access).
    /// Reset by [`StmtState::clear_exhaustion_state`] whenever a fresh
    /// execute positions a new result (see also `SQLMoreResults`'s
    /// `Rows`/`NoRows` arms, which reset it individually while landing on a
    /// further result within the same batch).
    pub(crate) result_set_exhausted: bool,
    /// Set alongside `result_set_exhausted`, but only when the wire has
    /// confirmed nothing remains anywhere in the batch — i.e. exactly when
    /// `release_busy_if_row_exhausted` (`exec_common.rs`) actually released
    /// the busy claim, not merely when the *current* result set ran out.
    /// `result_set_exhausted` alone is insufficient here: it is also set when
    /// a further result set is still pending (`DONE` carrying `MORE`), a case
    /// where this statement still owns the connection and `SQLMoreResults`
    /// must genuinely advance rather than fast-path.
    ///
    /// Lets `SQLMoreResults` report `SQL_NO_DATA` without touching the
    /// connection at all once this is `true` — matching msodbcsql, whose
    /// `SQLMoreResults` has no busy check of its own (`GetBatchCtxOrRecover`
    /// just falls through to `SQL_NO_DATA_FOUND` once the batch context is
    /// gone) and so is never blocked by a different statement that has since
    /// claimed the connection. Reset by [`StmtState::clear_exhaustion_state`]
    /// alongside `result_set_exhausted`.
    pub(crate) batch_exhausted: bool,
    /// A SQL Server error a read-ahead peek discovered past a row this
    /// statement had already finished delivering to the caller (see
    /// `release_busy_if_row_exhausted` in `exec_common.rs`). The call that
    /// found it has already committed to a success return for the row it
    /// delivered, so posting the diagnostic there would be silently lost —
    /// no return code tells the caller to look. Stashed here instead, for
    /// the next call that would otherwise short-circuit past the wire —
    /// `SQLFetch`'s `result_set_exhausted` fast path, `SQLMoreResults`, or a
    /// cursor close (`SQLCloseCursor` / `SQLFreeStmt(SQL_CLOSE)`, whose own
    /// drain can no longer discover it on the wire because the peek already
    /// consumed the terminating ERROR token) — to drain and fail on. The
    /// connection-scoped close sweep (`SQLEndTran`/autocommit/connection
    /// reset, `close_cursor_for_connection_op`) is the one exception: it
    /// still posts this to the statement's diagnostics but does not fail its
    /// own return, since that return code specifically means "the stream
    /// failed to drain," which a stale diagnostic on an already-closed batch
    /// does not make true. A block fetch defers an error that follows the rows
    /// it returned the same way. With `batch_exhausted` unset, the error failed
    /// only its own statement under `BatchErrorMode::Continue` and the batch is
    /// still reserved: the fetch that reports it keeps the cursor, and
    /// `SQLMoreResults` reports it as an error result before continuing.
    /// Cleared by [`StmtState::clear_exhaustion_state`],
    /// since both it and `result_set_exhausted` describe facts about the
    /// same now-superseded result set.
    pub(crate) pending_fetch_error: Option<TdsError>,
    /// Owned before the drained client can be reused by another statement.
    /// Delivered once by SQLMoreResults using the bindings current at that call.
    pub(crate) pending_output_params: Option<(Vec<ReturnValue>, Option<i32>)>,
    /// The prepared statement (rewritten SQL + server handle once materialized)
    /// stored by `SQLPrepare`, bundled with its `@P1..@Pn` marker count so the
    /// two can only be set together. The server-side prepare is deferred to
    /// `SQLExecute`. `Some` marks the statement as prepared; the handle is filled
    /// after the first execute.
    pub(crate) prepared: Option<PreparedPlan>,
    /// Earliest changed IPD ordinal since the last execution snapshot began.
    /// Survives a plan being staged, restored, or materialized by that execution.
    parameter_definition_changed: Option<usize>,
    /// Marker count of the accepted direct SQL, independent of a prepared plan.
    /// Retained across cursor close and parameter reset; replaced by new SQL.
    pub(crate) direct_marker_count: Option<usize>,
    /// Metadata inferred by `SQLDescribeParam`, indexed by parameter ordinal.
    /// The first describe call fills every marker; `SQLPrepare` invalidates it.
    pub(crate) parameter_metadata: Vec<ParameterDescription>,
    /// The `suggested_user_type_*` identities that came back with
    /// `parameter_metadata`, as `(ordinal - 1, names)` for UDT markers only.
    /// Kept beside the scalar descriptions rather than inside them so
    /// `ParameterDescription` stays `Copy`, and invalidated with them.
    ///
    /// Sorted by ordinal: `refine_ipd` binary-searches it on every cached
    /// describe, which a linear scan turned into O(N^3) work across a
    /// describe-all pass.
    ///
    /// `Arc`, not `Box`: the list has to be cloned out from under the STMT
    /// lock before `refine_ipd` can take the DESC lock, and that happens on
    /// every cache-served answer. Deep-copying each identity's strings there
    /// cost O(N^2) allocations across the same pass; sharing them makes it a
    /// refcount bump. The descriptor still keeps its own owned copy.
    pub(crate) parameter_udt_names: Vec<(usize, Arc<UdtNames>)>,
    /// Parameters bound via `SQLBindParameter`, indexed by `(ParameterNumber
    /// - 1)`. `None` slots are gaps left by binding a higher ordinal first.
    pub(crate) bound_params: Vec<Option<ParamSnapshot>>,
    /// Constituent columns of each table-valued parameter, captured while that
    /// parameter was the active `SQL_SOPT_SS_PARAM_FOCUS`. Keyed by the TVP's
    /// 1-based ordinal; each value holds the TVP's columns indexed by
    /// `(column ordinal - 1)`. `SQLBindParameter` under focus writes here
    /// instead of the top-level APD/IPD, mirroring msodbcsql routing a bind to
    /// the TVP's child descriptor. Read at execute to assemble the table's rows,
    /// and cleared whenever the parameter bindings are reset.
    pub(crate) tvp_column_bindings: BTreeMap<usize, Vec<Option<BoundParam>>>,
    /// Independent APD length and IPD octet-length overrides for focused TVP columns,
    /// keyed by the TVP ordinal and then zero-based column ordinal.
    pub(crate) tvp_column_overrides: BTreeMap<usize, Vec<Option<super::desc::TvpColumnOverrides>>>,
    pub(crate) tvp_column_layouts: BTreeMap<usize, DescHeader>,
    /// The identity of a prepared statement superseded by a re-prepare / rebind
    /// / `SQLExecDirect`, whose server handle awaits release with `sp_unprepare`.
    /// The drop is deferred to the next point that already holds the TDS client
    /// (execute / exec-direct) or to statement free, so bind/prepare stay
    /// I/O-free. Invariant: this is `None` whenever `prepared` holds a live
    /// handle (a new handle can only be acquired by an execute, which flushes any
    /// pending drop first). `mssql_tds::TdsClient::execute_prepared` relies on
    /// this: it is what keeps a live orphan from being discarded on the
    /// `sp_execute` reuse path.
    pub(crate) pending_unprepare: Option<StatementId>,
    pub(crate) parameter_array: Option<crate::api::execute::BatchClientResults>,
    /// Parameter-set completions a read-ahead found before msodbcsql would
    /// (past a buffered unbound row or an ERROR token). Published at the call
    /// where msodbcsql reads them; discarded with the cursor.
    pub(crate) deferred_array_update: Option<Box<crate::api::execute::ParameterArrayUpdate>>,
    /// Positioned on an empty parameter set by a navigation that reported a
    /// server-side set failure with no status array to carry it. msodbcsql
    /// treats that position as no result set while later sets stay reachable
    /// through `SQLMoreResults`: fetch and `SQLCloseCursor` report 24000,
    /// `SQLGetData` HY010, and `SQLDescribeCol` 07005 (measured on 18.6.2.1).
    pub(crate) error_result: bool,
    /// `true` when SQLFetch has positioned the cursor on a row ready for SQLGetData.
    pub(crate) row_positioned: bool,
    /// The column value captured by the most recent resume_row_to_column call, with its 1-based column index.
    pub(crate) last_captured: Option<(usize, ColumnValues)>,
    /// Original unread wire bytes for binary retries of a typed PLP conversion.
    /// `last_captured` separately retains decoded text, including character carry.
    pub(crate) captured_plp_wire: Option<CapturedPlpWire>,
    /// Complete non-PLP row captured by SQLFetch for subsequent SQLGetData calls.
    pub(crate) buffered_get_data_row: Option<BufferedGetDataRow>,
    /// Emptied row storage retained across fetches to avoid per-row allocations.
    pub(crate) spare_get_data_row: Option<BufferedGetDataRow>,
    /// Per 0-based column, the string or binary storage of a value last read
    /// from the wire, which the next wire read of that column decodes into
    /// instead of allocating. Never read as a value.
    pub(crate) column_seeds: Vec<Option<ColumnValues>>,
    /// Base type of `last_captured` when that column is `sql_variant`, with its
    /// 1-based column index. Set per value, since a variant column can hold a
    /// different type in every row.
    pub(crate) last_variant_base: Option<(usize, TdsDataType)>,
    /// `true` when the last resume consumed the row's final column
    /// (`CursorColumn::RowEnded`). Distinguishes "row exhausted" from "decoder
    /// paused at a PLP column" when `last_captured` is `None` (see
    /// `get_data.rs` resume path).
    pub(crate) row_exhausted: bool,
    /// Active PLP stream state; `None` when no PLP stream is in progress.
    pub(crate) active_plp: Option<ActivePlpStream>,
    /// 1-based column number of the last successful SQLGetData call on this row.
    /// Used to enforce forward-only column access (07009) and SQL_NO_DATA on re-read.
    pub(crate) current_row_last_col: usize,
    /// Byte/code-unit offset into the current non-PLP column's value, for
    /// resumable `SQLGetData`. `(1-based column, offset)`; `None` when no
    /// partial read is outstanding. The offset unit matches the target C type
    /// the column is being read as (bytes for `SQL_C_CHAR` and `SQL_C_BINARY`,
    /// UTF-16 code units for `SQL_C_WCHAR`); a single column's chunk loop uses
    /// one target type.
    pub(crate) partial_text_offset: Option<(usize, usize)>,
    /// Direct string path already validated for `(1-based column, C target type)`.
    pub(crate) direct_text_target: Option<(usize, SqlSmallInt)>,
    /// Client-copy eligibility for the current captured value, independent of source validation.
    pub(crate) captured_narrow_copy: Option<(ClientEncoding, bool)>,
    #[cfg(test)]
    pub(crate) captured_narrow_copy_scans: usize,
    /// Rows affected by the last execution, reported by `SQLRowCount`. `-1`
    /// means "not available" (no statement executed yet, a result-returning
    /// SELECT, DDL, or `SET NOCOUNT ON`) — matching msodbcsql's
    /// `SQL_NO_ROWCOUNT_TOTAL` default.
    pub(crate) row_count: i64,
    /// Remaining per-statement row counts from a pure-DML batch
    /// (`UPDATE; DELETE; INSERT`). `finish_execute` reports the first via
    /// `row_count` and queues the rest here; each `SQLMoreResults` pops the next
    /// (in memory — no cursor or connection), mirroring msodbcsql's one
    /// result set per DML statement.
    pub(crate) pending_row_counts: VecDeque<i64>,
    // The row-side header aliases (rows fetched, row status, row bind type and
    // offset) live on the ARD/IRD, not here: see `handles::desc`.
    /// The active application row descriptor for `SQL_ATTR_APP_ROW_DESC`:
    /// `None` means "use the implicit ARD" (`StmtHandle::ard`); `Some` holds
    /// an explicitly-allocated descriptor associated by
    /// `SQLSetStmtAttrW(SQL_ATTR_APP_ROW_DESC, ...)`. A raw pointer, not an
    /// owned handle — the DBC owns explicit descriptors, so freeing one resets
    /// every statement referencing it back to `None` (`free_handle::free_desc`).
    pub(crate) active_ard: Option<*mut c_void>,
    /// The active application parameter descriptor for
    /// `SQL_ATTR_APP_PARAM_DESC`. See [`Self::active_ard`].
    pub(crate) active_apd: Option<*mut c_void>,
    /// Statement lifecycle/status flags used for ODBC API state checks.
    pub(crate) state_flags: u32,
    /// The data-at-execution sequence in progress, if any. `Some` is exactly
    /// the ODBC "Need Data" state — see [`StmtState::needs_data`].
    pub(crate) dae: Option<DaeState>,
    /// `SQL_ATTR_QUERY_TIMEOUT` in seconds; `0` (the ODBC default) means no
    /// timeout. Seeded at allocation from the parent connection's
    /// [`DbcState::stmt_query_timeout`].
    ///
    /// Enforced against a running query (AB#46385): threaded into
    /// [`ExecuteOptions`](mssql_tds::connection::tds_client::ExecuteOptions)
    /// for every `execute*` call, so a non-zero value bounds the wait and
    /// surfaces `HYT00` on expiry, matching msodbcsql.
    pub(crate) query_timeout: u32,
    /// True only for a direct procedure RPC whose first binding consumes
    /// RETURNSTATUS. Text/prepared calls receive their return binding through
    /// a named RETURNVALUE instead of the wrapper RPC's status.
    pub(crate) call_returns_status: bool,
    /// `SQL_ATTR_MAX_ROWS`: cap on the number of rows returned from each result
    /// set; `0` (the ODBC default) means no cap.
    ///
    /// Unlike the rest of the S4 attributes this one is genuinely enforced.
    /// msodbcsql stops the cursor at the cap — a `SELECT TOP 10` under
    /// `MAX_ROWS = 3` yields exactly three rows — so merely storing the value
    /// would quietly hand the application seven rows it asked not to receive.
    pub(crate) max_rows: SqlULen,
    /// Rows already handed to the application from the current result set.
    /// Counted solely to enforce [`Self::max_rows`], and restarted by
    /// [`Self::begin_result_set`] because the cap is per result set.
    pub(crate) rows_returned: SqlULen,
    /// Statement attributes msodbcsql accepts and round-trips but that have no
    /// effect on this driver's forward-only, read-only cursor.
    pub(crate) inert_attrs: InertStmtAttrs,
    /// SQL Server vendor statement attributes (`SQL_SOPT_SS_*`), which unlike
    /// the inert set validate their value before storing it.
    pub(crate) vendor_attrs: VendorStmtAttrs,
    /// Query-notification message text (`SQL_SOPT_SS_QUERYNOTIFICATION_MSGTEXT`)
    /// and options (`..._OPTIONS`). The only two string-valued statement
    /// attributes, so they sit beside [`Self::vendor_attrs`] rather than in it.
    /// Stored and round-tripped; query notifications themselves are a separate
    /// feature.
    pub(crate) qn_msgtext: String,
    pub(crate) qn_options: String,
    /// Ordinal of the command being processed within the current batch, which
    /// is what `SQL_SOPT_SS_CURRENT_COMMAND` reports: `0` before execute, then
    /// one per result set begun. msodbcsql holds the final value once the batch
    /// is exhausted rather than advancing past it.
    pub(crate) current_command: SqlULen,
}

/// Statement attributes msodbcsql stores and round-trips without acting on,
/// paired with the default it reports before any set.
///
/// Every entry was measured against msodbcsql 18 rather than taken from the
/// ODBC headers, because several defaults are driver choices rather than
/// specification values: `SQL_ATTR_SIMULATE_CURSOR` reports `SQL_SC_UNIQUE`
/// and `SQL_ATTR_CURSOR_SENSITIVITY` reports `SQL_INSENSITIVE` even though the
/// header default is `SQL_UNSPECIFIED`. See `docs/attributes_plan.md` §8.
///
/// Descriptor-resident attributes (`SQL_ROWSET_SIZE` and the header aliases)
/// do not belong here even when unconsumed: they must follow a descriptor swap.
const INERT_STMT_ATTRS: &[(SqlInteger, SqlULen)] = &[
    (
        odbc_types::SQL_ATTR_CURSOR_SENSITIVITY,
        odbc_types::SQL_INSENSITIVE,
    ),
    (odbc_types::SQL_ATTR_NOSCAN, 0),
    (odbc_types::SQL_ATTR_ASYNC_ENABLE, 0),
    (odbc_types::SQL_ATTR_KEYSET_SIZE, 0),
    (
        odbc_types::SQL_ATTR_SIMULATE_CURSOR,
        odbc_types::SQL_SC_UNIQUE,
    ),
    (odbc_types::SQL_ATTR_RETRIEVE_DATA, odbc_types::SQL_RD_ON),
    (odbc_types::SQL_ATTR_USE_BOOKMARKS, 0),
    (odbc_types::SQL_ATTR_ENABLE_AUTO_IPD, 0),
    (odbc_types::SQL_ATTR_FETCH_BOOKMARK_PTR, 0),
    (odbc_types::SQL_ATTR_METADATA_ID, 0),
];

/// The subset of [`INERT_STMT_ATTRS`] the execution path actually reads back.
///
/// These are stored and round-tripped like the rest of the inert set, but
/// storing them is *not* without effect, so they must not be reported as
/// ignored. Keep this in step with the consumers:
/// - `SQL_ATTR_NOSCAN` via [`InertStmtAttrs::noscan`] (`prepare`, `exec_direct`,
///   `execute`).
const HONOURED_INERT_STMT_ATTRS: &[SqlInteger] = &[odbc_types::SQL_ATTR_NOSCAN];

/// One bit per [`INERT_STMT_ATTRS`] entry, set the first time that attribute is
/// reported as stored without effect.
///
/// Latched per attribute rather than once for the whole category. The two
/// cursor substitutions can share a single latch because they post `01S02` to
/// the caller on every call, so suppressing a repeat loses nothing. This arm
/// returns `SQL_SUCCESS` with no diagnostic at all, which makes the trace line
/// the only channel that ever reports the attribute was ignored — a shared
/// latch would silence the *first* report of every attribute after the first,
/// and that information has no other outlet.
static IGNORED_ATTR_REPORTED: AtomicU32 = AtomicU32::new(0);

const _: () = assert!(
    INERT_STMT_ATTRS.len() <= u32::BITS as usize,
    "IGNORED_ATTR_REPORTED holds one bit per inert attribute"
);

/// Values for the [`INERT_STMT_ATTRS`] identifiers, positionally aligned with
/// that table.
///
/// A flat array keyed by a linear scan is deliberate: the set is small and
/// fixed, and holding the identifiers and their defaults in one auditable
/// table keeps a measured default from drifting away from the attribute it
/// belongs to, which one struct field per attribute would invite.
#[derive(Debug, Clone)]
pub(crate) struct InertStmtAttrs([SqlULen; INERT_STMT_ATTRS.len()]);

impl Default for InertStmtAttrs {
    fn default() -> Self {
        let mut values = [0; INERT_STMT_ATTRS.len()];
        for (slot, (_, default)) in values.iter_mut().zip(INERT_STMT_ATTRS) {
            *slot = *default;
        }
        Self(values)
    }
}

impl InertStmtAttrs {
    /// The identifiers this store covers, in table order. Test-only: it exists
    /// so a new entry cannot be added without an asserted msodbcsql default.
    #[cfg(test)]
    pub(crate) fn identifiers() -> impl Iterator<Item = SqlInteger> {
        INERT_STMT_ATTRS.iter().map(|(id, _)| *id)
    }

    fn index_of(attribute: SqlInteger) -> Option<usize> {
        INERT_STMT_ATTRS.iter().position(|(id, _)| *id == attribute)
    }

    /// Returns whether `attribute` belongs to this store without changing it.
    pub(crate) fn contains(&self, attribute: SqlInteger) -> bool {
        Self::index_of(attribute).is_some()
    }

    /// Returns whether the execution path reads `attribute` back after it is
    /// stored. See [`HONOURED_INERT_STMT_ATTRS`]; the complement is the set
    /// that is genuinely accepted-and-ignored.
    pub(crate) fn is_honoured(attribute: SqlInteger) -> bool {
        HONOURED_INERT_STMT_ATTRS.contains(&attribute)
    }

    /// Returns whether `attribute` has not yet been reported as stored without
    /// effect in this process, claiming the report if so.
    ///
    /// See [`IGNORED_ATTR_REPORTED`]: each identifier reports once, so a caller
    /// that sets several ignored attributes hears about each of them, while one
    /// that re-sets the same attribute per statement does not repeat. An
    /// identifier outside the table is not latched — it cannot reach this path
    /// today, and reporting it is the safer answer if it ever does.
    pub(crate) fn claim_ignored_report(attribute: SqlInteger) -> bool {
        let Some(index) = Self::index_of(attribute) else {
            return true;
        };
        let bit = 1u32 << index;
        IGNORED_ATTR_REPORTED.fetch_or(bit, Ordering::Relaxed) & bit == 0
    }

    /// Returns the stored value, or `None` when `attribute` is not one of the
    /// inert identifiers.
    pub(crate) fn get(&self, attribute: SqlInteger) -> Option<SqlULen> {
        Self::index_of(attribute).map(|i| self.0[i])
    }

    /// True when `SQL_ATTR_NOSCAN` is on, i.e. the application has asked the
    /// driver not to scan its SQL for ODBC escape sequences.
    ///
    /// The attribute keeps its measured get/set behaviour — it is stored and
    /// round-tripped like the rest of the inert set — but the execution path
    /// now reads it, so it actually suppresses translation.
    pub(crate) fn noscan(&self) -> bool {
        self.get(odbc_types::SQL_ATTR_NOSCAN) == Some(odbc_types::SQL_NOSCAN_ON)
    }

    /// Stores `value`, returning whether `attribute` is an inert identifier.
    pub(crate) fn set(&mut self, attribute: SqlInteger, value: SqlULen) -> bool {
        match Self::index_of(attribute) {
            Some(i) => {
                self.0[i] = value;
                true
            }
            None => false,
        }
    }
}

/// One data-at-execution parameter: the token `SQLParamData` returns, how
/// many bytes the application promised for it, and the plan `dae_plan`
/// resolved from the binding at execute time.
///
/// Keeping these fields together means the execution-time token and declared
/// length cannot drift away from the binding they describe.
#[derive(Debug, Clone)]
pub(crate) struct DaeParam {
    /// 0-based index into [`StmtState::bound_params`], and equally the
    /// parameter's position in the RPC list, which is built in the same order.
    pub(crate) bound_index: usize,
    /// The role this token plays in the DAE protocol.
    pub(crate) target: DaeTarget,
    /// `ParameterValuePtr` with the execution's bind offset already applied.
    pub(crate) value_ptr: SqlPointer,
    /// Total byte count declared by `SQL_LEN_DATA_AT_EXEC(n)`; `None` for
    /// `SQL_DATA_AT_EXEC`, where the application promised no total.
    pub(crate) expected_len: Option<usize>,
    /// Whether the value must be collected before the RPC can open.
    buffered: bool,
    /// A TVP cell that cannot be written chunk by chunk: its bytes are
    /// collected and converted when it closes, then written into the open
    /// table. Unlike `buffered`, this never holds the RPC back.
    collect_cell: bool,
    /// `ColumnSize` applied to the accumulated chunk total as the chunks
    /// arrive, so the `22001` lands on the same `SQLPutData` msodbcsql puts it
    /// on. `None` when the bound is left to the close-time conversion.
    pub(crate) length_limit: Option<DaeLengthLimit>,
    /// The binding as of this execution, kept so a buffered value can be
    /// declared and converted from `ParameterType` when it closes.
    pub(crate) binding: BoundParam,
    pub(crate) long_as_max: bool,
    /// The binding's UDT identity, owned here because the descriptor snapshot
    /// it came from does not outlive the execute that parks this sequence.
    pub(crate) udt_names: Option<Arc<UdtNames>>,
    /// How a streamed chunk is re-encoded on its way to the wire. Filled in
    /// when the sequence is parked, where the connection's collation is known.
    pub(crate) transcode: Option<DaeTranscode>,
    /// Original TVP cell binding and child-array layout, positioned only after
    /// the application declares the current row batch.
    pub(crate) tvp_cell_binding: Option<TvpCellBinding>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TvpCellBinding {
    pub(crate) binding: BoundParam,
    pub(crate) bind_offset: isize,
    pub(crate) bind_type: SqlULen,
}

impl DaeParam {
    /// Opens a data-at-execution parameter. Named rather than built as a
    /// literal so a field added later cannot break a construction site written
    /// in parallel.
    pub(crate) fn new(
        bound_index: usize,
        expected_len: Option<usize>,
        buffered: bool,
        length_limit: Option<DaeLengthLimit>,
        binding: BoundParam,
        udt_names: Option<Arc<UdtNames>>,
        long_as_max: bool,
    ) -> Self {
        Self {
            bound_index,
            target: DaeTarget::Parameter,
            value_ptr: binding.parameter_value_ptr,
            expected_len,
            buffered,
            collect_cell: false,
            length_limit,
            binding,
            long_as_max,
            udt_names,
            transcode: None,
            tvp_cell_binding: None,
        }
    }

    pub(crate) fn with_tvp_cell_binding(
        mut self,
        binding: BoundParam,
        bind_offset: isize,
        bind_type: SqlULen,
    ) -> Self {
        self.tvp_cell_binding = Some(TvpCellBinding {
            binding,
            bind_offset,
            bind_type,
        });
        self
    }

    pub(crate) fn with_target(mut self, target: DaeTarget) -> Self {
        self.target = target;
        self
    }

    /// Marks a TVP cell whose bytes are collected and written whole when it
    /// closes. See [`DaeParam::collects`].
    pub(crate) fn collecting_cell(mut self, collect: bool) -> Self {
        self.collect_cell = collect;
        self
    }

    /// A streamed parameter with no `ColumnSize` bound, for the tests that only
    /// exercise the sequencing and declared-length rules.
    #[cfg(test)]
    pub(crate) fn unbounded(
        bound_index: usize,
        value_ptr: SqlPointer,
        expected_len: Option<usize>,
    ) -> Self {
        let binding = BoundParam {
            input_output_type: crate::api::odbc_types::SQL_PARAM_INPUT,
            c_type: crate::api::odbc_types::SQL_C_BINARY,
            sql_type: crate::api::odbc_types::SQL_VARBINARY,
            column_size: 0,
            decimal_digits: 0,
            app_datetime_interval_code: None,
            sql_datetime_interval_code: None,
            app_precision: 0,
            app_scale: 0,
            parameter_value_ptr: value_ptr,
            buffer_length: 0,
            strlen_or_ind_ptr: std::ptr::null_mut(),
            octet_length_ptr: std::ptr::null_mut(),
        };
        Self::new(bound_index, expected_len, false, None, binding, None, false)
    }

    /// Same, with the binding's C and SQL types set, for the tests that depend
    /// on the pairing — `SQL_NTS` sizing reads the C type, and the transcode is
    /// derived from both.
    #[cfg(test)]
    pub(crate) fn with_binding_types(mut self, c_type: SqlSmallInt, sql_type: SqlSmallInt) -> Self {
        self.binding.c_type = c_type;
        self.binding.sql_type = sql_type;
        self
    }

    /// Same, with a `ColumnSize` bound attached, for the tests that exercise
    /// trimming against the declared-length promise.
    #[cfg(test)]
    pub(crate) fn with_length_limit(mut self, limit: DaeLengthLimit) -> Self {
        self.length_limit = Some(limit);
        self
    }

    pub(crate) fn is_buffered(&self) -> bool {
        self.buffered
    }

    /// Whether `SQLPutData` accumulates this value instead of sending each
    /// chunk: a buffered parameter, or a TVP cell converted whole.
    pub(crate) fn collects(&self) -> bool {
        self.buffered || self.collect_cell
    }

    #[cfg(test)]
    pub(crate) fn set_buffered(&mut self, buffered: bool) {
        self.buffered = buffered;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaeTarget {
    Parameter,
    TvpRowControl {
        tvp_index: usize,
        row_index: usize,
    },
    TvpCell {
        tvp_index: usize,
        row_index: usize,
        column_index: usize,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct BufferedTvpCell {
    pub(crate) tvp_index: usize,
    pub(crate) row_index: usize,
    pub(crate) column_index: usize,
    pub(crate) bytes: Vec<u8>,
    pub(crate) is_null: bool,
    pub(crate) value: Option<mssql_tds::datatypes::sqltypes::SqlType>,
}

/// How much of the open data-at-execution parameter the application has
/// supplied. Reset as a unit whenever the cursor advances.
#[derive(Debug, Default)]
pub(crate) struct DaeProgress {
    /// Bytes supplied by `SQLPutData`, counted before any trimming or
    /// conversion to match msodbcsql's `cbDataAppGiven`. This is the total the
    /// `SQL_LEN_DATA_AT_EXEC(n)` promise is checked against, so it has to count
    /// what the application handed over rather than what survived.
    pub(crate) bytes_sent: usize,
    /// Units kept after `ColumnSize` trimming -- msodbcsql's
    /// `cbDataSentToServer`. Padding trimmed away does not consume the
    /// declaration's budget, so this trails `bytes_sent` whenever a chunk was
    /// trimmed, and the two must not be conflated: the declared-length check
    /// reads the first, the `ColumnSize` bound the second. Counted in the
    /// bound's own unit, which is UTF-16 code units for a `SQL_C_CHAR` buffer
    /// and bytes otherwise.
    pub(crate) retained_units: usize,
    /// Set by the first `SQLPutData` for this parameter, including zero-length
    /// and NULL writes. Closing a parameter without one is a sequence error in
    /// msodbcsql.
    pub(crate) put_data_called: bool,
    /// The parameter was supplied as SQL NULL, so the declared-length check is
    /// skipped, as in msodbcsql.
    pub(crate) is_null: bool,
    /// Row count supplied for the current TVP batch; zero ends the table.
    pub(crate) tvp_row_batch_count: Option<usize>,
    /// Chunks collected for a [`DaePlan::Buffer`] parameter, converted when it
    /// closes. Empty for a streamed one.
    pub(crate) buffer: Vec<u8>,
    /// Bytes of a character split across two `SQLPutData` calls, held until the
    /// chunk that completes it arrives.
    pub(crate) carry: Vec<u8>,
    /// Bytes of a *pad unit* split across two calls -- the first byte of a
    /// `SQL_C_WCHAR` code unit whose second byte is still to come. Held by the
    /// length bound rather than the transcoder, because measuring or dropping it
    /// would shift every later chunk off the application's code-unit grid.
    pub(crate) unit_carry: Vec<u8>,
}

/// A data-at-execution sequence in progress: everything the statement holds
/// between the `SQL_NEED_DATA` returned by `SQLExecute` / `SQLExecDirect` and
/// the `SQLParamData` that finishes the streaming RPC.
///
/// Grouped rather than spread across the statement so the whole sequence is
/// established and torn down in one move, and so no field can outlive it.
#[derive(Debug)]
pub(crate) struct DaeState {
    /// The wire lease, parked here while the DBC's wire stays reserved
    /// by this statement. Private, with `call_in_flight`, so the two can only
    /// move together — see [`DaeState::checkout_client`].
    client: Option<WireLease>,
    /// `true` while `SQLPutData` or `SQLParamData` holds the client for network
    /// I/O.
    call_in_flight: bool,
    /// The prepared plan stashed for the sequence, written back to
    /// [`StmtState::prepared`] when it ends. `None` for `SQLExecDirect`, which
    /// runs ad-hoc `sp_executesql` and has no plan to restore.
    prepared: Option<PreparedPlan>,
    /// Superseded handle retained until the deferred RPC opens. TDS releases
    /// it before streaming, or piggybacks it on a materialized execute.
    orphaned: Option<StatementId>,
    /// The streamed parameters, in original parameter order.
    params: Vec<DaeParam>,
    /// Which of `params` is open. `None` until the first `SQLParamData`, which
    /// only hands the application a pointer.
    pub(crate) cursor: Option<usize>,
    /// Progress on the parameter named by `cursor`.
    pub(crate) progress: DaeProgress,
    /// Set when at least one parameter is [`DaePlan::Buffer`]. No RPC is open
    /// for the sequence: the values are collected as their parameters close and
    /// the execute runs from the last `SQLParamData`, because a buffered
    /// parameter's declaration is not known until its bytes are all in.
    pub(crate) deferred: bool,
    /// Buffered scalar values that follow an already-open streamed RPC are
    /// collected and inserted at their declared parameter boundaries.
    pub(crate) streaming_buffered: bool,
    /// Collected values for buffered parameters as `(bound index, bytes,
    /// is_null)`, in close order.
    pub(crate) buffered: Vec<(usize, Vec<u8>, bool)>,
    /// Buffered TVP cell payloads, kept separate from top-level parameter
    /// buffers because several cells contribute to one RPC parameter.
    pub(crate) tvp_cells: Vec<BufferedTvpCell>,
    /// Number of rows accepted from all input batches, by TVP parameter.
    pub(crate) tvp_row_counts: BTreeMap<usize, usize>,
    /// `(first output row, exclusive end)` for the current input batch.
    pub(crate) tvp_batches: BTreeMap<usize, (usize, usize)>,
    /// Cached token boundary, row extent, and row-zero cell templates for TVPs
    /// whose DAE row-control stream has been staged.
    tvp_staging: BTreeMap<usize, TvpStagingState>,
    /// The RPC parameters as `build_named_params` materialized them at execute
    /// time, data-at-execution slots included as placeholders. The deferred
    /// execute replaces only those slots and keeps the rest verbatim.
    ///
    /// Retains already-converted non-DAE values while deferred parameters
    /// arrive. This snapshot does not permit rebinding or parameter reset
    /// during Need Data; the Driver Manager rejects those calls with HY010.
    pub(crate) prebuilt: Vec<RpcParameter>,
    /// Rewritten SQL for a deferred `SQLExecDirect`, which runs ad-hoc
    /// `sp_executesql` and has no prepared plan to execute instead.
    pub(crate) sql: Option<String>,
    /// Remaining `SQL_ATTR_QUERY_TIMEOUT` budget captured at execute time, so
    /// the deferred execute is charged the same allowance as an immediate one.
    pub(crate) timeout_secs: u32,
    /// A buffered conversion dropped non-zero fractional digits. Retained when
    /// a mixed sequence switches to streaming so its final call can report 01S07.
    pub(crate) fractional_truncated: bool,
    /// The TVP whose rows are being written into the open RPC. Its header went
    /// out when the RPC opened it; it closes when the cursor leaves its tokens.
    pub(crate) open_tvp: Option<usize>,
}

#[derive(Debug)]
struct TvpStagingState {
    segment_end: usize,
    staged_end: usize,
    cell_templates: Vec<(usize, DaeParam)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TvpBatchStageError {
    CapacityExceeded,
    InvalidState,
    MemoryAllocation,
    Overflow,
}

impl DaeState {
    pub(crate) fn new(
        client: WireLease,
        prepared: Option<PreparedPlan>,
        orphaned: Option<StatementId>,
        params: Vec<DaeParam>,
    ) -> Self {
        Self {
            client: Some(client),
            call_in_flight: false,
            prepared,
            orphaned,
            params,
            cursor: None,
            progress: DaeProgress::default(),
            deferred: false,
            streaming_buffered: false,
            buffered: Vec::new(),
            tvp_cells: Vec::new(),
            tvp_row_counts: BTreeMap::new(),
            tvp_batches: BTreeMap::new(),
            tvp_staging: BTreeMap::new(),
            prebuilt: Vec::new(),
            sql: None,
            timeout_secs: 0,
            fractional_truncated: false,
            open_tvp: None,
        }
    }

    /// Marks the sequence as one whose execute runs when the last parameter
    /// closes, rather than one already streaming into an open RPC.
    pub(crate) fn deferred(
        mut self,
        prebuilt: Vec<RpcParameter>,
        sql: Option<String>,
        timeout_secs: u32,
    ) -> Self {
        self.deferred = true;
        self.prebuilt = prebuilt;
        self.sql = sql;
        self.timeout_secs = timeout_secs;
        self
    }

    pub(crate) fn with_streaming_buffered(mut self) -> Self {
        self.streaming_buffered = true;
        self
    }

    /// No parameter still to be visited needs collecting, so every value the RPC
    /// has to declare up front is in hand and it can be opened.
    ///
    /// Read from the cursor forward rather than from the plan of the parameter
    /// just closed: a buffered parameter bound later in the list still has to be
    /// collected first, because the RPC cannot declare it without its bytes.
    /// Parameters are offered in bind order -- reordering them so every streamed
    /// one could stream would change the order `SQLParamData` hands tokens back,
    /// which an application that counts calls rather than comparing tokens would
    /// silently mispair. Bind order costs a streamed parameter bound *before* a
    /// buffered one its streaming, and nothing else.
    pub(crate) fn buffered_phase_complete(&self) -> bool {
        match self.cursor {
            Some(cursor) => self
                .params
                .get(cursor..)
                .is_some_and(|rest| !rest.is_empty() && rest.iter().all(|p| !p.is_buffered())),
            None => false,
        }
    }

    /// Switches the sequence from collecting to streaming once its RPC is open,
    /// giving each remaining parameter the transcode its chunks need.
    pub(crate) fn begin_streaming_phase(&mut self, client: WireLease, collation: SqlCollation) {
        for param in &mut self.params {
            if !param.is_buffered() && param.transcode.is_none() {
                let validates_encoded_input = param
                    .length_limit
                    .is_some_and(|limit| limit.requires_encoded_input());
                let mut transcode =
                    DaeTranscode::new(param.binding.c_type, param.binding.sql_type, collation);
                if validates_encoded_input {
                    transcode = transcode.with_passthrough_validation();
                }
                if validates_encoded_input || !transcode.is_passthrough() {
                    param.transcode = Some(transcode);
                }
            }
        }
        self.deferred = false;
        self.return_client(client);
    }

    /// The parameters, for the deferred execute's rebuild.
    pub(crate) fn params(&self) -> &[DaeParam] {
        &self.params
    }

    pub(crate) fn current_param_mut(&mut self) -> Option<&mut DaeParam> {
        self.params.get_mut(self.cursor?)
    }

    /// Takes the prepared plan back out when the deferred execute runs.
    pub(crate) fn take_prepared(&mut self) -> Option<PreparedPlan> {
        self.prepared.take()
    }

    /// Transfers orphan cleanup to the deferred execute, whether it opens a
    /// stream or sends the collected values together.
    pub(crate) fn take_orphaned(&mut self) -> Option<StatementId> {
        self.orphaned.take()
    }

    /// Puts the plan and orphaned handle back on the sequence, symmetric to
    /// [`DaeState::take_prepared`] and [`DaeState::take_orphaned`].
    ///
    /// A sequence that opened its RPC partway through has to hold them again:
    /// the closing `take_dae` restores `StmtState` *from* these fields, so
    /// leaving them empty would overwrite the live plan with `None` and leave a
    /// successfully executed statement unprepared.
    pub(crate) fn restore_plan(
        &mut self,
        prepared: Option<PreparedPlan>,
        orphaned: Option<StatementId>,
    ) {
        self.prepared = prepared;
        self.orphaned = orphaned;
    }

    /// Checks the client out for a network write, so no lock is held across the
    /// I/O. `None` means the sequence has no client to give, which is internal
    /// state corruption. Pairs with [`DaeState::return_client`].
    #[must_use = "a checked-out client must be returned or disposed of"]
    pub(crate) fn checkout_client(&mut self) -> Option<WireLease> {
        let client = self.client.take()?;
        self.call_in_flight = true;
        Some(client)
    }

    /// Parks the client back on the sequence after a write completes.
    pub(crate) fn return_client(&mut self, client: WireLease) {
        self.client = Some(client);
        self.call_in_flight = false;
    }

    /// `true` while `SQLPutData` or `SQLParamData` holds the client for network
    /// I/O. `SQLCancel` is the one call an application may make on a busy
    /// statement from another thread, and during this window the sequence is not
    /// `SQLCancel`'s to reset: the owning thread is about to write back into it.
    pub(crate) fn call_in_flight(&self) -> bool {
        self.call_in_flight
    }

    /// The parameter the cursor is on; `None` before the first `SQLParamData`
    /// and once the last parameter has been closed.
    pub(crate) fn current_param(&self) -> Option<&DaeParam> {
        self.params.get(self.cursor?)
    }

    pub(crate) fn with_tvp_row_counts(mut self, row_counts: BTreeMap<usize, usize>) -> Self {
        self.tvp_batches.extend(
            row_counts
                .iter()
                .map(|(&index, &count)| (index, (0, count))),
        );
        self.tvp_row_counts = row_counts;
        self
    }

    pub(crate) fn stage_tvp_batch(
        &mut self,
        tvp_index: usize,
        row_index: usize,
        batch_count: usize,
    ) -> Result<(), TvpBatchStageError> {
        let current_index = self.cursor.ok_or(TvpBatchStageError::InvalidState)?;
        let capacity = self
            .params
            .get(current_index)
            .filter(|param| {
                matches!(
                    param.target,
                    DaeTarget::TvpRowControl {
                        tvp_index: target,
                        row_index: target_row,
                    } if target == tvp_index && target_row == row_index
                )
            })
            .map(|param| param.binding.column_size)
            .ok_or(TvpBatchStageError::InvalidState)?;
        let batch_end = row_index
            .checked_add(batch_count)
            .ok_or(TvpBatchStageError::Overflow)?;
        if batch_end > capacity {
            return Err(TvpBatchStageError::CapacityExceeded);
        }
        if batch_count == 0 {
            return Ok(());
        }

        self.cache_tvp_staging_state(tvp_index)?;
        let staging = self
            .tvp_staging
            .get(&tvp_index)
            .ok_or(TvpBatchStageError::InvalidState)?;
        let segment_end = staging.segment_end;
        let staged_end = staging.staged_end;
        if batch_end <= staged_end {
            return Ok(());
        }

        let current_control = self
            .params
            .get(current_index)
            .cloned()
            .ok_or(TvpBatchStageError::InvalidState)?;
        let additional_rows = batch_end - staged_end;
        let token_count = additional_rows
            .checked_mul(
                staging
                    .cell_templates
                    .len()
                    .checked_add(1)
                    .ok_or(TvpBatchStageError::Overflow)?,
            )
            .ok_or(TvpBatchStageError::Overflow)?;
        let buffered_cell_count = additional_rows
            .checked_mul(staging.cell_templates.len())
            .ok_or(TvpBatchStageError::Overflow)?;
        let mut staged = Vec::new();
        staged
            .try_reserve_exact(token_count)
            .map_err(|_| TvpBatchStageError::MemoryAllocation)?;

        for row in staged_end..batch_end {
            if row != staged_end {
                let mut row_control = current_control.clone();
                row_control.target = DaeTarget::TvpRowControl {
                    tvp_index,
                    row_index: row,
                };
                staged.push(row_control);
            }
            for (column_index, template) in &staging.cell_templates {
                let Some(layout) = template.tvp_cell_binding else {
                    return Err(TvpBatchStageError::InvalidState);
                };
                let mut cell = template.clone();
                cell.target = DaeTarget::TvpCell {
                    tvp_index,
                    row_index: row,
                    column_index: *column_index,
                };
                cell.binding = layout.binding;
                cell.value_ptr = layout.binding.parameter_value_ptr;
                cell.expected_len = None;
                staged.push(cell);
            }
        }
        let mut terminal = current_control;
        terminal.target = DaeTarget::TvpRowControl {
            tvp_index,
            row_index: batch_end,
        };
        staged.push(terminal);

        let staged_len = staged.len();
        self.params
            .try_reserve(staged_len)
            .map_err(|_| TvpBatchStageError::MemoryAllocation)?;
        // Only a deferred execute keeps the cells; an open RPC writes them.
        if self.deferred {
            self.tvp_cells
                .try_reserve(buffered_cell_count)
                .map_err(|_| TvpBatchStageError::MemoryAllocation)?;
        }
        self.params.splice(segment_end + 1..segment_end + 1, staged);
        for (&cached_tvp, state) in &mut self.tvp_staging {
            if cached_tvp == tvp_index {
                state.segment_end += staged_len;
                state.staged_end = batch_end;
            } else if state.segment_end > segment_end {
                state.segment_end += staged_len;
            }
        }
        Ok(())
    }

    fn cache_tvp_staging_state(&mut self, tvp_index: usize) -> Result<(), TvpBatchStageError> {
        if self.tvp_staging.contains_key(&tvp_index) {
            return Ok(());
        }

        let segment_end = self
            .params
            .iter()
            .rposition(|param| {
                matches!(
                    param.target,
                    DaeTarget::TvpRowControl { tvp_index: target, .. }
                        | DaeTarget::TvpCell { tvp_index: target, .. }
                        if target == tvp_index
                )
            })
            .ok_or(TvpBatchStageError::InvalidState)?;
        let params = &self.params[..=segment_end];
        let staged_end = params
            .iter()
            .filter_map(|param| match param.target {
                DaeTarget::TvpRowControl {
                    tvp_index: target,
                    row_index,
                } if target == tvp_index => Some(row_index),
                _ => None,
            })
            .max()
            .ok_or(TvpBatchStageError::InvalidState)?;
        let template_count = params
            .iter()
            .filter(|param| {
                matches!(
                    param.target,
                    DaeTarget::TvpCell {
                        tvp_index: target,
                        row_index: 0,
                        ..
                    } if target == tvp_index
                )
            })
            .count();
        let mut cell_templates = Vec::new();
        cell_templates
            .try_reserve_exact(template_count)
            .map_err(|_| TvpBatchStageError::MemoryAllocation)?;
        for param in params {
            if let DaeTarget::TvpCell {
                tvp_index: target,
                row_index: 0,
                column_index,
            } = param.target
                && target == tvp_index
            {
                cell_templates.push((column_index, param.clone()));
            }
        }
        cell_templates.sort_unstable_by_key(|(column_index, _)| *column_index);
        if cell_templates
            .iter()
            .enumerate()
            .any(|(expected, (actual, _))| expected != *actual)
        {
            return Err(TvpBatchStageError::InvalidState);
        }

        self.tvp_staging.insert(
            tvp_index,
            TvpStagingState {
                segment_end,
                staged_end,
                cell_templates,
            },
        );
        Ok(())
    }

    pub(crate) fn position_current_tvp_cell(&mut self) -> Result<(), ()> {
        let Some(DaeTarget::TvpCell {
            tvp_index,
            row_index,
            ..
        }) = self.current_param().map(|param| param.target)
        else {
            return Ok(());
        };
        let Some(&(batch_start, batch_end)) = self.tvp_batches.get(&tvp_index) else {
            return Err(());
        };
        if row_index < batch_start || row_index >= batch_end {
            return Err(());
        }
        let Some(param) = self.current_param_mut() else {
            return Err(());
        };
        let Some(layout) = param.tvp_cell_binding else {
            return Ok(());
        };
        param.binding = layout
            .binding
            .for_row(
                row_index - batch_start,
                layout.bind_offset,
                layout.bind_type,
            )
            .map_err(|_| ())?;
        param.value_ptr = param.binding.parameter_value_ptr;
        Ok(())
    }

    /// Opens the next parameter, discarding the closed one's progress. Called
    /// by every `SQLParamData`, including the first, which opens parameter 0.
    pub(crate) fn advance(&mut self) {
        self.cursor = Some(self.cursor.map_or(0, |current| current + 1));
        self.progress = DaeProgress::default();
    }

    /// Whether `SQLPutData` accumulates the open value rather than sending it:
    /// everything does while the execute is deferred.
    pub(crate) fn current_collects(&self) -> bool {
        self.deferred || self.current_param().is_some_and(DaeParam::collects)
    }

    /// Closes the TVP row-control token the cursor is on with the row count
    /// `SQLPutData` recorded. A positive count opens that batch's first row; zero
    /// ends the table and moves past its remaining tokens. Returns `true` when
    /// the table ended.
    pub(crate) fn close_tvp_row_control(&mut self) -> Result<bool, &'static str> {
        let Some(DaeTarget::TvpRowControl {
            tvp_index,
            row_index,
        }) = self.current_param().map(|param| param.target)
        else {
            return Err("the open data-at-execution token is not a TVP row control");
        };
        let Some(batch_count) = self.progress.tvp_row_batch_count else {
            return Err("TVP row-control value was not captured");
        };
        if batch_count == 0 {
            self.advance_past_tvp(tvp_index);
            return Ok(true);
        }
        let batch_end = row_index
            .checked_add(batch_count)
            .ok_or("TVP row batch count overflowed")?;
        let row_count = self.tvp_row_counts.entry(tvp_index).or_default();
        *row_count = row_count
            .checked_add(batch_count)
            .ok_or("accumulated TVP row count overflowed")?;
        self.tvp_batches.insert(tvp_index, (row_index, batch_end));
        self.advance();
        Ok(false)
    }

    /// Drops the tokens behind the cursor. Once the RPC is open nothing reads
    /// them again, so a TVP refilled batch by batch keeps only its current
    /// batch instead of a token for every row it ever sent.
    pub(crate) fn discard_consumed_tokens(&mut self) {
        debug_assert!(
            !self.deferred,
            "a deferred execute rebuilds from every token"
        );
        let Some(consumed) = self.cursor.filter(|&cursor| cursor > 0) else {
            return;
        };
        let consumed = consumed.min(self.params.len());
        self.params.drain(..consumed);
        self.cursor = self.cursor.map(|cursor| cursor - consumed);
        self.tvp_staging
            .retain(|_, state| state.segment_end >= consumed);
        for state in self.tvp_staging.values_mut() {
            state.segment_end -= consumed;
        }
    }

    /// Number of tokens the sequence still holds.
    #[cfg(test)]
    pub(crate) fn token_count(&self) -> usize {
        self.params.len()
    }

    /// A false TVP row-control marker terminates that table. Its remaining
    /// pre-staged cell and row tokens must not be presented to the application.
    pub(crate) fn advance_past_tvp(&mut self, tvp_index: usize) {
        let next = self.cursor.map_or(0, |current| current + 1);
        let end = self
            .params
            .get(next..)
            .and_then(|rest| {
                rest.iter().position(|param| {
                    !matches!(
                        param.target,
                        DaeTarget::TvpRowControl {
                            tvp_index: target,
                            ..
                        } | DaeTarget::TvpCell {
                            tvp_index: target,
                            ..
                        } if target == tvp_index
                    )
                })
            })
            .map_or(self.params.len(), |offset| next + offset);
        self.cursor = Some(end);
        self.progress = DaeProgress::default();
    }

    /// Builds a sequence with no parked client, for tests that exercise the
    /// validation paths reached before any network write.
    #[cfg(test)]
    pub(crate) fn for_test(params: Vec<DaeParam>, cursor: Option<usize>) -> Self {
        Self {
            client: None,
            call_in_flight: false,
            prepared: None,
            orphaned: None,
            params,
            cursor,
            progress: DaeProgress::default(),
            deferred: false,
            streaming_buffered: false,
            buffered: Vec::new(),
            tvp_cells: Vec::new(),
            tvp_row_counts: BTreeMap::new(),
            tvp_batches: BTreeMap::new(),
            tvp_staging: BTreeMap::new(),
            prebuilt: Vec::new(),
            sql: None,
            timeout_secs: 0,
            fractional_truncated: false,
            open_tvp: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_call_in_flight(&mut self, in_flight: bool) {
        self.call_in_flight = in_flight;
    }
}

/// How msodbcsql validates a vendor statement attribute's value.
///
/// Each rule was established by sweeping the value space against msodbcsql 18
/// and recording where it flipped from success to `HY024`, not by reading the
/// documented constants — two attributes accept values the headers do not name,
/// and two reject every value the headers do name.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ValueRule {
    /// Accepts exactly these values.
    OneOf(&'static [SqlULen]),
    /// Accepts any value in this inclusive range.
    Range(SqlULen, SqlULen),
    /// Recognized, but refuses every value. Both attributes in this class name
    /// features the driver does not implement (table-valued parameters, Always
    /// Encrypted), and msodbcsql itself refuses them here too — including their
    /// documented "off" value, and including `SQL_SOPT_SS_COLUMN_ENCRYPTION` on
    /// a connection opened with `ColumnEncryption=Enabled`.
    Rejected,
    /// Reported by the get path but not settable. Set is left to fall through
    /// to the identifier-rejection path, because msodbcsql answers `HY092`
    /// ("invalid attribute identifier") rather than `HY024` for these.
    GetOnly,
}

/// Vendor statement attributes, their msodbcsql defaults, and the values
/// msodbcsql accepts for each.
///
/// Held as one table for the same reason as [`INERT_STMT_ATTRS`]: the default
/// and the accept rule are both measurements, and keeping them adjacent to the
/// identifier stops one from drifting without the other.
const VENDOR_STMT_ATTRS: &[(SqlInteger, SqlULen, ValueRule)] = &[
    (
        odbc_types::SQL_SOPT_SS_TEXTPTR_LOGGING,
        odbc_types::SQL_TL_ON,
        ValueRule::OneOf(&[0, 1]),
    ),
    (
        odbc_types::SQL_SOPT_SS_CURRENT_COMMAND,
        0,
        ValueRule::GetOnly,
    ),
    (
        odbc_types::SQL_SOPT_SS_HIDDEN_COLUMNS,
        0,
        ValueRule::OneOf(&[0, 1]),
    ),
    (
        odbc_types::SQL_SOPT_SS_NOBROWSETABLE,
        0,
        ValueRule::OneOf(&[0, 1]),
    ),
    (
        odbc_types::SQL_SOPT_SS_REGIONALIZE,
        0,
        ValueRule::OneOf(&[0, 1]),
    ),
    (
        odbc_types::SQL_SOPT_SS_CURSOR_OPTIONS,
        0,
        ValueRule::Range(0, odbc_types::SQL_CO_MAX),
    ),
    (
        odbc_types::SQL_SOPT_SS_NOCOUNT_STATUS,
        odbc_types::SQL_NC_ON,
        ValueRule::GetOnly,
    ),
    (
        odbc_types::SQL_SOPT_SS_DEFER_PREPARE,
        odbc_types::SQL_DP_ON,
        ValueRule::OneOf(&[0, 1]),
    ),
    (
        odbc_types::SQL_SOPT_SS_QUERYNOTIFICATION_TIMEOUT,
        odbc_types::SQL_QN_TIMEOUT_DEFAULT,
        // Zero is rejected, unlike most ODBC timeouts where it means "no limit",
        // and the ceiling is i32::MAX rather than the full SQLULEN width:
        // msodbcsql answers HY024 from 2^31 upwards on 64-bit.
        ValueRule::Range(1, i32::MAX as SqlULen),
    ),
    (odbc_types::SQL_SOPT_SS_PARAM_FOCUS, 0, ValueRule::Rejected),
    (
        odbc_types::SQL_SOPT_SS_NAME_SCOPE,
        0,
        ValueRule::Range(0, odbc_types::SQL_SS_NAME_SCOPE_MAX),
    ),
    (
        odbc_types::SQL_SOPT_SS_COLUMN_ENCRYPTION,
        0,
        ValueRule::Rejected,
    ),
];

/// Values for the [`VENDOR_STMT_ATTRS`] identifiers, positionally aligned with
/// that table.
#[derive(Debug, Clone)]
pub(crate) struct VendorStmtAttrs([SqlULen; VENDOR_STMT_ATTRS.len()]);

impl Default for VendorStmtAttrs {
    fn default() -> Self {
        let mut values = [0; VENDOR_STMT_ATTRS.len()];
        for (slot, (_, default, _)) in values.iter_mut().zip(VENDOR_STMT_ATTRS) {
            *slot = *default;
        }
        Self(values)
    }
}

impl VendorStmtAttrs {
    /// The identifiers this store covers, in table order. Test-only: it exists
    /// so a new entry cannot be added without an asserted msodbcsql default.
    #[cfg(test)]
    pub(crate) fn identifiers() -> impl Iterator<Item = SqlInteger> {
        VENDOR_STMT_ATTRS.iter().map(|(id, _, _)| *id)
    }

    fn index_of(attribute: SqlInteger) -> Option<usize> {
        VENDOR_STMT_ATTRS
            .iter()
            .position(|(id, _, _)| *id == attribute)
    }

    /// Whether `attribute` is a vendor attribute the set path owns.
    ///
    /// False for the get-only identifiers, so they fall through to the
    /// identifier-rejection path and answer `HY092` rather than `HY024`.
    pub(crate) fn is_settable(attribute: SqlInteger) -> bool {
        Self::index_of(attribute)
            .is_some_and(|i| !matches!(VENDOR_STMT_ATTRS[i].2, ValueRule::GetOnly))
    }

    /// Returns the stored value, or `None` when `attribute` is not a vendor
    /// statement attribute.
    pub(crate) fn get(&self, attribute: SqlInteger) -> Option<SqlULen> {
        Self::index_of(attribute).map(|i| self.0[i])
    }

    /// Stores `SQL_SOPT_SS_PARAM_FOCUS` directly, bypassing the static value
    /// rule. Its validity depends on the statement's bound parameters (a valid
    /// table-valued-parameter ordinal, or 0 to restore top-level binding)
    /// rather than a fixed range, so the caller validates against the IPD and
    /// this writes the slot. The value still reads back through [`Self::get`].
    pub(crate) fn store_param_focus(&mut self, value: SqlULen) {
        if let Some(i) = Self::index_of(odbc_types::SQL_SOPT_SS_PARAM_FOCUS) {
            self.0[i] = value;
        }
    }

    /// Validates `value` against the attribute's measured rule, storing it and
    /// returning `true` on success.
    ///
    /// A rejected value leaves the previous one in place, which is what
    /// msodbcsql does — a failed set is not a reset. Callers are expected to
    /// have checked [`Self::is_settable`]; anything else is reported as
    /// rejected rather than silently accepted.
    pub(crate) fn set(&mut self, attribute: SqlInteger, value: SqlULen) -> bool {
        let Some(i) = Self::index_of(attribute) else {
            return false;
        };
        let accepted = match VENDOR_STMT_ATTRS[i].2 {
            ValueRule::OneOf(allowed) => allowed.contains(&value),
            ValueRule::Range(lo, hi) => (lo..=hi).contains(&value),
            ValueRule::Rejected | ValueRule::GetOnly => false,
        };
        if accepted {
            self.0[i] = value;
        }
        accepted
    }
}

/// A prepared statement bundled with the marker count of its rewritten SQL, so
/// the two can only be set together (the count is a property of the rewritten
/// `@P1..@Pn` text and must always agree with it).
#[derive(Debug)]
pub(crate) struct PreparedPlan {
    pub(crate) stmt: PreparedStatement,
    /// Number of `@P1..@Pn` markers in `stmt`'s SQL, computed once at prepare so
    /// `SQLExecute` builds the parameter list without re-scanning the text.
    pub(crate) marker_count: usize,
    /// The statement text exactly as the application supplied it, before escape
    /// translation and marker rewriting.
    ///
    /// Kept because the rewritten text is lossy for metadata: `SQLDescribeParam`
    /// has to translate escapes even when `SQL_ATTR_NOSCAN` is on, and by then
    /// `{? = call proc(?)}` would already have become `{@P1 = call proc(@P2)}`,
    /// where the canonical return marker is no longer recognisable.
    pub(crate) original_sql: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatementDescriptor {
    Ard,
    Apd,
    Ird,
    Ipd,
}

impl StatementDescriptor {
    pub(crate) fn resolve(self, state: &StmtState, stmt: &StmtHandle) -> SqlHandle {
        match self {
            Self::Ard => state.effective_ard(stmt),
            Self::Apd => state.effective_apd(stmt),
            Self::Ird => stmt.ird,
            Self::Ipd => stmt.ipd,
        }
    }

    fn implicit(self, stmt: &StmtHandle) -> SqlHandle {
        match self {
            Self::Ard => stmt.ard,
            Self::Apd => stmt.apd,
            Self::Ird => stmt.ird,
            Self::Ipd => stmt.ipd,
        }
    }
}

/// Keeps an explicit descriptor registered until the last descriptor access.
/// Implicit descriptors borrow the statement's lifetime without a parent lock.
pub(crate) struct DescriptorAccess<'a> {
    desc: &'a DescHandle,
    parent: Option<MutexGuard<'a, DbcState>>,
}

impl std::ops::Deref for DescriptorAccess<'_> {
    type Target = DescHandle;

    fn deref(&self) -> &DescHandle {
        self.desc
    }
}

impl DescriptorAccess<'_> {
    pub(crate) fn readers_through(
        &self,
        want_fetch: bool,
        want_exec: bool,
    ) -> Result<(bool, bool), ()> {
        match &self.parent {
            Some(parent) => self
                .desc
                .readers_through_locked(parent, want_fetch, want_exec),
            None => self.desc.readers_through(want_fetch, want_exec),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParameterDescription {
    pub(crate) data_type: SqlSmallInt,
    pub(crate) parameter_size: SqlULen,
    pub(crate) decimal_digits: SqlSmallInt,
    pub(crate) nullable: SqlSmallInt,
}

impl StmtState {
    pub(crate) fn apply_parameter_definition_changes(&mut self) {
        if let Some(first_changed) = self.parameter_definition_changed.take()
            && self
                .prepared
                .as_ref()
                .is_some_and(|plan| first_changed <= plan.marker_count)
        {
            self.orphan_prepared_handle();
        }
    }

    pub(crate) fn has_state(&self, mask: u32) -> bool {
        (self.state_flags & mask) != 0
    }

    pub(crate) fn set_state(&mut self, mask: u32) {
        self.state_flags |= mask;
    }

    pub(crate) fn clear_state(&mut self, mask: u32) {
        self.state_flags &= !mask;
    }

    /// Clears everything AB#47508's read-ahead peek can leave behind, so a
    /// fresh result set never inherits a previous one's exhaustion state or
    /// deferred diagnostics. Called from every `finish_execute` terminal
    /// branch, the all-`SQL_PARAM_IGNORE` batch early return, and
    /// `close_cursor.rs`'s `reset_cursor_state` — folded into one method so
    /// the invariant lives in a single place rather than several call sites
    /// that could each independently drift or be missed.
    pub(crate) fn clear_exhaustion_state(&mut self) {
        self.result_set_exhausted = false;
        self.batch_exhausted = false;
        self.pending_fetch_error = None;
        self.pending_output_params = None;
        self.deferred_array_update = None;
        self.error_result = false;
    }

    /// The statement's currently *effective* ARD: the explicit descriptor
    /// associated via `SQLSetStmtAttrW(SQL_ATTR_APP_ROW_DESC, ...)`, or the
    /// permanent implicit `stmt.ard` when none is associated. This is the
    /// descriptor `SQLBindCol` writes into and `SQLFetchScroll` reads from
    /// (AB#47437) — the same resolution `SQLGetStmtAttrW` already reports
    /// back to the application (`set_stmt_attr.rs`).
    pub(crate) fn effective_ard(&self, stmt: &StmtHandle) -> *mut c_void {
        self.active_ard.unwrap_or(stmt.ard)
    }

    /// The statement's currently *effective* APD. See [`Self::effective_ard`].
    pub(crate) fn effective_apd(&self, stmt: &StmtHandle) -> *mut c_void {
        self.active_apd.unwrap_or(stmt.apd)
    }

    /// Makes `metadata` the current result set, restarting the
    /// `SQL_ATTR_MAX_ROWS` budget and advancing the batch command ordinal.
    ///
    /// The cap is per result set, so every path that advances onto a new one
    /// must come through here; assigning `column_metadata` directly would leave
    /// a spent budget in place and truncate the next result set.
    ///
    /// This is the *advance* form, for `SQLMoreResults`. The first result set of
    /// a new execution goes through [`Self::begin_batch`] instead, so that the
    /// command ordinal restarts rather than climbing across executions.
    pub(crate) fn begin_result_set(&mut self, metadata: Vec<ColumnMetadata>) {
        self.column_metadata = metadata;
        self.result_generation = self.result_generation.wrapping_add(1);
        self.refresh_metadata_caches();
        self.rows_returned = 0;
        self.current_command += 1;
    }

    /// Rebuilds result-set data derived from `column_metadata`.
    pub(crate) fn refresh_metadata_caches(&mut self) {
        self.column_names_utf16.clear();
        self.column_names_utf16.extend(
            self.column_metadata
                .iter()
                .map(|column| column.column_name.encode_utf16().collect()),
        );
        self.has_json_columns = self
            .column_metadata
            .iter()
            .any(|column| column.data_type == TdsDataType::Json);
        // Sized here so keeping a seed never allocates on a row.
        self.column_seeds.clear();
        self.column_seeds
            .resize_with(self.column_metadata.len(), || None);
    }

    /// Clears result metadata and every cache derived from it.
    pub(crate) fn clear_result_metadata(&mut self) {
        self.column_metadata.clear();
        self.result_generation = self.result_generation.wrapping_add(1);
        self.column_names_utf16.clear();
        self.has_json_columns = false;
        self.column_seeds.clear();
    }

    /// Makes `metadata` the first result set of a new execution.
    ///
    /// Identical to [`Self::begin_result_set`] except that the batch command
    /// ordinal restarts, so `SQL_SOPT_SS_CURRENT_COMMAND` answers 1 on the
    /// first result set of every execution. msodbcsql restarts it per execute
    /// and holds the final value across `SQLCloseCursor` /
    /// `SQLFreeStmt(SQL_CLOSE)`, so a statement handle reused for a second
    /// query reports 1 again rather than continuing to climb.
    pub(crate) fn begin_batch(&mut self, metadata: Vec<ColumnMetadata>) {
        self.current_command = 0;
        self.begin_result_set(metadata);
    }

    /// Whether `SQL_ATTR_MAX_ROWS` has already been satisfied for the current
    /// result set, meaning the cursor must report end-of-data without pulling
    /// another row.
    pub(crate) fn max_rows_reached(&self) -> bool {
        self.max_rows != 0 && self.rows_returned >= self.max_rows
    }

    /// Clears all row-stream state (cursor invalidated, no PLP in progress).
    pub(crate) fn reset_row_stream(&mut self) {
        self.row_positioned = false;
        self.last_captured = None;
        self.captured_plp_wire = None;
        self.buffered_get_data_row = None;
        self.last_variant_base = None;
        self.row_exhausted = false;
        self.retire_active_plp();
        self.current_row_last_col = 0;
        self.partial_text_offset = None;
        self.direct_text_target = None;
        self.captured_narrow_copy = None;
    }

    /// Makes a new stream for `column` the active one, over the allocations
    /// the last retired stream left.
    pub(crate) fn open_plp_stream(
        &mut self,
        column: usize,
        encoding: PlpEncoding,
        narrow_encoding: Option<ResolvedEncoding>,
    ) -> &mut ActivePlpStream {
        self.retire_active_plp();
        let storage = std::mem::take(&mut self.plp_storage);
        self.active_plp.insert(ActivePlpStream::with_storage(
            column,
            encoding,
            narrow_encoding,
            storage,
        ))
    }

    /// Ends the active PLP stream, if any, keeping its emptied allocations for
    /// the next one.
    pub(crate) fn retire_active_plp(&mut self) {
        // Every `SQLGetData` call comes through here; checking first keeps
        // `take` from copying the whole empty `Option` out each time.
        if self.active_plp.is_some()
            && let Some(stream) = self.active_plp.take()
        {
            self.plp_storage = stream.into_storage();
        }
    }

    /// Takes back a buffer leased from `plp_read_scratch`.
    pub(crate) fn return_plp_read_scratch(&mut self, buffer: Vec<u8>) {
        self.plp_read_scratch = recycled(buffer);
    }

    /// Positions the row stream on a freshly fetched row: clears all per-row
    /// state, then marks the cursor as positioned for `SQLGetData`. This is the
    /// "begin a new row" counterpart to `reset_row_stream`'s "invalidate"; both
    /// clear the same fields, but keeping them named apart means a future
    /// row-scoped field that must differ between the two cases can't silently
    /// inherit the invalidate value.
    ///
    /// The previous row's storage outlives it: the buffered row becomes the
    /// spare a later fetch decodes into, whether or not every column was read.
    pub(crate) fn begin_row(&mut self) {
        if let Some((column, value)) = self.last_captured.take() {
            self.keep_captured_storage(column, value);
        }
        if self.spare_get_data_row.is_none() {
            self.spare_get_data_row = self.buffered_get_data_row.take();
        }
        self.reset_row_stream();
        self.row_positioned = true;
    }

    /// Keeps the storage of a value captured from 1-based `column` for a later
    /// row: in its slot of the buffered row it was taken from, or else as the
    /// seed of the column's next wire read.
    pub(crate) fn keep_captured_storage(&mut self, column: usize, value: ColumnValues) {
        let Some(index) = column.checked_sub(1) else {
            return;
        };
        if let Some(row) = self.buffered_get_data_row.as_mut()
            && !row.wire_deferred
        {
            if let Some(slot) = row.values.get_mut(index) {
                *slot = Some(value);
            }
            return;
        }
        self.keep_column_seed(index, value);
    }

    /// Keeps string or binary storage for the next wire read of 0-based
    /// column `index`.
    pub(crate) fn keep_column_seed(&mut self, index: usize, value: ColumnValues) {
        // Only values the size of a non-PLP column: a typed PLP capture can
        // be arbitrarily large.
        let reusable = match &value {
            ColumnValues::String(text) => text.bytes.capacity() <= MAX_SEED_CAPACITY,
            ColumnValues::Bytes(bytes) => bytes.capacity() <= MAX_SEED_CAPACITY,
            _ => false,
        };
        if !reusable {
            return;
        }
        if let Some(slot) = self.column_seeds.get_mut(index) {
            *slot = Some(value);
        }
    }

    /// Moves the current prepared statement's live server handle into
    /// `pending_unprepare` (keeping its SQL in `prepared` so the next execute
    /// re-prepares it) so the next execute / exec-direct — or statement free —
    /// releases it with `sp_unprepare`. Called by re-prepare, rebind, and
    /// `SQLExecDirect` when the current prepared plan is superseded. No network
    /// I/O.
    pub(crate) fn orphan_prepared_handle(&mut self) {
        let Some(plan) = self.prepared.as_mut() else {
            return;
        };
        let Some(id) = plan.stmt.take_id() else {
            // No materialized handle to release; the statement stays in place.
            return;
        };
        if let Some(previous) = self.pending_unprepare.replace(id) {
            debug_assert!(
                false,
                "orphan_prepared_handle: a pending unprepare already exists"
            );
            error!(
                orphaned = ?previous,
                "orphan_prepared_handle: overwriting a pending unprepare — handle leaked until disconnect"
            );
        }
    }

    /// Resets all data-at-execution streaming state and hands back the parked
    /// client, if the sequence still held one. Call after a DAE sequence
    /// completes, is cancelled, or fails.
    ///
    /// The prepared plan and orphaned handle the sequence was holding are
    /// restored in the same step, so the statement is never observable as idle
    /// but unprepared. The caller owns the returned client and must dispose of
    /// it — `None` means a `SQLPutData` / `SQLParamData` call has it checked
    /// out and will dispose of it itself.
    #[must_use = "the parked client must be cancelled and returned to the connection"]
    pub(crate) fn take_dae(&mut self) -> Option<WireLease> {
        let dae = self.dae.take()?;
        self.prepared = dae.prepared;
        self.pending_unprepare = dae.orphaned;
        dae.client
    }

    /// `true` while the statement is in the ODBC "Need Data" state, suspended
    /// until `SQLPutData` / `SQLParamData` supply the data-at-execution
    /// parameter values.
    pub(crate) fn needs_data(&self) -> bool {
        self.dae.is_some()
    }

    /// The application's `ParameterValuePtr` for the open DAE parameter — the
    /// token `SQLParamData` hands back so the application knows which parameter
    /// to supply. Null when no parameter is open.
    pub(crate) fn dae_current_value_ptr(&self) -> SqlPointer {
        self.dae
            .as_ref()
            .and_then(DaeState::current_param)
            .map_or(std::ptr::null_mut(), |param| param.value_ptr)
    }

    /// The C type of the open DAE parameter, which `SQLPutData` needs to size
    /// an `SQL_NTS` chunk. Reads the binding snapshot taken at execute time
    /// rather than `bound_params`, so it agrees with the type the chunks are
    /// transcoded with. Rebinding/reset during Need Data is a DM-enforced
    /// HY010 sequence error, not a supported way to change this snapshot.
    pub(crate) fn dae_current_c_type(&self) -> Option<SqlSmallInt> {
        self.dae
            .as_ref()?
            .current_param()
            .map(|param| param.binding.c_type)
    }
}

impl HasDiagnostics for StmtState {
    fn diag_records(&self) -> &[DiagRecord] {
        &self.diag_records
    }
    fn diag_records_mut(&mut self) -> &mut DiagRecords {
        &mut self.diag_records
    }
}

// SAFETY: The raw pointer `parent_dbc` prevents auto-impl of Send/Sync.
// `parent_dbc` is set once at construction and never mutated. The parent DBC
// is guaranteed alive because the DM ensures all STMTs are freed before
// calling SQLFreeConnect on the parent DBC.
unsafe impl Send for StmtHandle {}
unsafe impl Sync for StmtHandle {}

#[derive(Debug, Default)]
struct StatementCancellation {
    handle: CancelHandle,
    trace_execution: Option<u64>,
    requested: bool,
    waiters: usize,
    operation_waiters: usize,
    cancelling: bool,
}

const OPERATION_ACTIVE: u8 = 1;
const OPERATION_NOTIFY: u8 = 2;

impl StatementCancellation {
    fn notify_waiters(&self, finished: &Condvar) {
        if self.waiters != 0 || self.operation_waiters != 0 {
            finished.notify_all();
        }
    }

    fn replace_handle(&mut self, timeout_secs: u32) {
        self.handle = CancelHandle::new();
        self.handle.set_cancel_timeout_secs(timeout_secs);
    }
}

pub(crate) struct StatementOperation<'a> {
    stmt: &'a StmtHandle,
    active: bool,
}

impl StatementOperation<'_> {
    /// Finish an unsignalled call, retaining ownership when cancellation needs settling.
    #[inline]
    pub(crate) fn finish_unless_cancelled(&mut self) -> Result<bool, odbc_types::SqlReturn> {
        if self.finish_uncontended() {
            return Ok(true);
        }
        self.finish_unless_cancelled_slow()
    }

    #[inline]
    fn finish_uncontended(&mut self) -> bool {
        // A canceller or queued operation sets NOTIFY before checking ACTIVE,
        // so a successful exchange needs neither the mutex nor a wakeup.
        if !self.stmt.cancel.is_poisoned()
            && self
                .stmt
                .operation_state
                .compare_exchange(OPERATION_ACTIVE, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.active = false;
            return true;
        }
        false
    }

    #[cold]
    fn finish_unless_cancelled_slow(&mut self) -> Result<bool, odbc_types::SqlReturn> {
        let Ok(state) = self.stmt.cancel.lock() else {
            error!("finishing DAE operation: cancel mutex poisoned");
            return Err(odbc_types::SQL_ERROR);
        };
        if state.requested {
            return Ok(false);
        }
        self.stmt
            .operation_state
            .store(OPERATION_NOTIFY, Ordering::Release);
        self.active = false;
        state.notify_waiters(&self.stmt.operation_finished);
        Ok(true)
    }
}

impl Drop for StatementOperation<'_> {
    fn drop(&mut self) {
        if !self.active || self.finish_uncontended() {
            return;
        }
        match self.stmt.cancel.lock() {
            Ok(mut state) => {
                // This call settled the signal; the latched token must not
                // reach a later call that reuses the statement's handle.
                if state.requested {
                    state.replace_handle(self.stmt.parent_dbc().cancel_timeout_secs());
                }
                self.stmt
                    .operation_state
                    .store(OPERATION_NOTIFY, Ordering::Release);
                state.notify_waiters(&self.stmt.operation_finished);
            }
            Err(_) => error!("finishing statement operation: cancel mutex poisoned"),
        }
    }
}

pub(crate) struct StatementCancel<'a> {
    stmt: &'a StmtHandle,
    pub(crate) interrupted: bool,
}

impl Drop for StatementCancel<'_> {
    fn drop(&mut self) {
        match self.stmt.cancel.lock() {
            Ok(mut state) => {
                state.waiters -= 1;
                state.cancelling = false;
                state.notify_waiters(&self.stmt.operation_finished);
            }
            Err(_) => error!("finishing cancellation: cancel mutex poisoned"),
        }
    }
}

impl StmtHandle {
    /// Re-resolves an explicit association under DBC -> STMT, then retains
    /// only DBC while the caller accesses DESC. Never retain across I/O.
    pub(crate) fn access_descriptor(
        &self,
        role: StatementDescriptor,
        resolved: SqlHandle,
    ) -> Result<DescriptorAccess<'_>, ()> {
        let implicit = role.implicit(self);
        let (raw, parent) = if self.owns_implicit_desc(resolved) {
            (resolved, None)
        } else {
            let Ok(parent) = self.parent_dbc().inner.lock() else {
                error!("accessing statement descriptor: dbc mutex poisoned");
                return Err(());
            };
            let raw = {
                let Ok(state) = self.inner.lock() else {
                    error!("accessing statement descriptor: stmt mutex poisoned");
                    return Err(());
                };
                role.resolve(&state, self)
            };
            if raw != implicit && !parent.descriptors.contains(&raw) {
                error!("accessing statement descriptor: association is not registered");
                return Err(());
            }
            (raw, Some(parent))
        };
        // SAFETY: implicit descriptors live with self; explicit descriptors
        // cannot be unregistered or freed while the parent guard is held.
        let desc = unsafe { handle_from_raw::<DescHandle>(raw) };
        Ok(DescriptorAccess { desc, parent })
    }

    #[cfg(test)]
    pub(crate) fn cancellation_state_for_test(&self) -> (bool, bool) {
        let state = self.cancel.lock().unwrap();
        (
            self.operation_state.load(Ordering::Acquire) & OPERATION_ACTIVE != 0,
            state.requested,
        )
    }

    /// Track the whole call, including its final client hand-back and state
    /// updates. The guard holds no mutex across I/O.
    #[inline]
    pub(crate) fn begin_operation(&self) -> Result<StatementOperation<'_>, odbc_types::SqlReturn> {
        if self.trace.is_none()
            && !self.cancel.is_poisoned()
            && self
                .operation_state
                .compare_exchange(0, OPERATION_ACTIVE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return Ok(StatementOperation {
                stmt: self,
                active: true,
            });
        }
        self.begin_operation_slow()
    }

    #[cold]
    fn begin_operation_slow(&self) -> Result<StatementOperation<'_>, odbc_types::SqlReturn> {
        let Ok(mut state) = self.cancel.lock() else {
            error!("starting statement operation: cancel mutex poisoned");
            return Err(odbc_types::SQL_ERROR);
        };
        self.operation_state
            .fetch_or(OPERATION_NOTIFY, Ordering::AcqRel);
        while self.operation_state.load(Ordering::Acquire) & OPERATION_ACTIVE != 0
            || state.waiters != 0
        {
            state.operation_waiters += 1;
            state = match self.operation_finished.wait(state) {
                Ok(state) => state,
                Err(_) => {
                    error!("waiting for statement operation: cancel mutex poisoned");
                    return Err(odbc_types::SQL_ERROR);
                }
            };
            state.operation_waiters -= 1;
        }
        state.trace_execution = self
            .trace
            .as_ref()
            .and_then(|trace| trace.operation_execution());
        state.requested = false;
        self.operation_state.store(
            OPERATION_ACTIVE
                | if state.operation_waiters != 0 {
                    OPERATION_NOTIFY
                } else {
                    0
                },
            Ordering::Release,
        );
        Ok(StatementOperation {
            stmt: self,
            active: true,
        })
    }

    /// Signal before waiting, and keep a new call from entering until this
    /// cancellation has finished inspecting any parked DAE state.
    pub(crate) fn cancel_operation(&self) -> Result<StatementCancel<'_>, odbc_types::SqlReturn> {
        let Ok(mut state) = self.cancel.lock() else {
            error!("cancelling statement operation: cancel mutex poisoned");
            return Err(odbc_types::SQL_ERROR);
        };
        let interrupted = self
            .operation_state
            .fetch_or(OPERATION_NOTIFY, Ordering::AcqRel)
            & OPERATION_ACTIVE
            != 0;
        if let Some(trace) = &self.trace {
            trace.correlate_cancellation(if interrupted {
                state.trace_execution
            } else {
                trace.last_execution()
            });
        }
        state
            .handle
            .set_cancel_timeout_secs(self.parent_dbc().cancel_timeout_secs());
        if interrupted {
            state.requested = true;
            state.handle.cancel();
        }
        state.waiters += 1;
        while self.operation_state.load(Ordering::Acquire) & OPERATION_ACTIVE != 0
            || state.cancelling
        {
            state = match self.operation_finished.wait(state) {
                Ok(state) => state,
                Err(_) => {
                    error!("waiting for cancellation settlement: cancel mutex poisoned");
                    return Err(odbc_types::SQL_ERROR);
                }
            };
        }
        state.cancelling = true;
        Ok(StatementCancel {
            stmt: self,
            interrupted,
        })
    }

    /// Publish an attribute change to existing execution children, without taking `inner`.
    pub(crate) fn refresh_cancel_timeout(&self) -> Result<(), odbc_types::SqlReturn> {
        let Ok(mut cancel) = self.cancel.lock() else {
            error!("updating cancellation timeout: cancel mutex poisoned");
            return Err(odbc_types::SQL_ERROR);
        };
        cancel
            .handle
            .set_cancel_timeout_secs(self.parent_dbc().cancel_timeout_secs());
        Ok(())
    }

    /// Publish while holding `inner`, before setting EXEC_STARTED. Cancellation
    /// and replacement serialize on `cancel`, so an old signal cannot reach a
    /// subsequent execution.
    pub(crate) fn new_execution_cancel(&self) -> Result<CancelHandle, odbc_types::SqlReturn> {
        let Ok(mut cancel) = self.cancel.lock() else {
            error!("starting execution: cancel mutex poisoned");
            return Err(odbc_types::SQL_ERROR);
        };
        cancel.replace_handle(self.parent_dbc().cancel_timeout_secs());
        if cancel.requested {
            cancel.handle.cancel();
        }
        Ok(cancel.handle.child_handle())
    }

    /// Continue the same execution when SQLParamData opens a deferred RPC.
    pub(crate) fn execution_cancel(&self) -> Result<CancelHandle, odbc_types::SqlReturn> {
        let Ok(cancel) = self.cancel.lock() else {
            error!("continuing execution: cancel mutex poisoned");
            return Err(odbc_types::SQL_ERROR);
        };
        Ok(cancel.handle.child_handle())
    }

    /// Called after releasing descriptor locks. Records beyond this SQL's
    /// markers cannot change its prepared declaration.
    /// A plan parked in DAE is not a mutation target: SQLBindParameter and
    /// associated descriptor setters are disallowed during Need Data (HY010).
    pub(crate) fn invalidate_parameter_definition(&self, first_changed: usize) -> Result<(), ()> {
        let Ok(mut state) = self.inner.lock() else {
            error!("invalidating parameter definition: stmt mutex poisoned");
            return Err(());
        };
        state.parameter_definition_changed = Some(
            state
                .parameter_definition_changed
                .map_or(first_changed, |previous| previous.min(first_changed)),
        );
        if state
            .prepared
            .as_ref()
            .is_some_and(|plan| first_changed <= plan.marker_count)
        {
            state.orphan_prepared_handle();
        }
        Ok(())
    }

    /// `query_timeout` is the parent connection's current
    /// [`DbcState::stmt_query_timeout`](crate::handles::dbc::DbcState); a
    /// statement starts at the connection-level default rather than always at
    /// zero (msodbcsql `sqlcfunc.cpp:173`).
    pub(crate) fn new(parent_dbc: *mut c_void, query_timeout: u32) -> Self {
        Self {
            trace: mssql_tds::trace_context::enabled().then(std::sync::Arc::default),
            object_type: HandleType::Stmt,
            parent_dbc,
            max_length: AtomicUsize::new(0),
            ard: handle_to_raw(Box::new(DescHandle::new(
                DescKind::AppRow,
                SQL_DESC_ALLOC_AUTO,
                parent_dbc,
            ))),
            apd: handle_to_raw(Box::new(DescHandle::new(
                DescKind::AppParam,
                SQL_DESC_ALLOC_AUTO,
                parent_dbc,
            ))),
            ird: handle_to_raw(Box::new(DescHandle::new(
                DescKind::ImpRow,
                SQL_DESC_ALLOC_AUTO,
                parent_dbc,
            ))),
            ipd: handle_to_raw(Box::new(DescHandle::new(
                DescKind::ImpParam,
                SQL_DESC_ALLOC_AUTO,
                parent_dbc,
            ))),
            cancel: Mutex::new(StatementCancellation::default()),
            param_focus_gate: Mutex::new(()),
            operation_state: AtomicU8::new(0),
            operation_finished: Condvar::new(),
            inner: Mutex::new(StmtState {
                diag_records: Default::default(),
                fetch_bindings: Vec::new(),
                text_output: TextOutput::UTF8,
                column_metadata: Vec::new(),
                result_generation: 0,
                column_names_utf16: Vec::new(),
                has_json_columns: false,
                plp_prefetch_scratch: Vec::new(),
                bound_plp: None,
                plp_storage: PlpStreamStorage::default(),
                plp_read_scratch: Vec::new(),
                result_set_exhausted: false,
                batch_exhausted: false,
                pending_fetch_error: None,
                pending_output_params: None,
                prepared: None,
                parameter_definition_changed: None,
                direct_marker_count: None,
                parameter_metadata: Vec::new(),
                parameter_udt_names: Vec::new(),
                bound_params: Vec::new(),
                tvp_column_bindings: BTreeMap::new(),
                tvp_column_overrides: BTreeMap::new(),
                tvp_column_layouts: BTreeMap::new(),
                pending_unprepare: None,
                parameter_array: None,
                deferred_array_update: None,

                error_result: false,
                row_positioned: false,
                last_captured: None,
                captured_plp_wire: None,
                buffered_get_data_row: None,
                spare_get_data_row: None,
                column_seeds: Vec::new(),
                last_variant_base: None,
                row_exhausted: false,
                active_plp: None,
                current_row_last_col: 0,
                partial_text_offset: None,
                direct_text_target: None,
                captured_narrow_copy: None,
                #[cfg(test)]
                captured_narrow_copy_scans: 0,
                row_count: -1,
                pending_row_counts: VecDeque::new(),
                active_ard: None,
                active_apd: None,
                state_flags: 0,
                dae: None,
                query_timeout,
                call_returns_status: false,
                max_rows: 0,
                rows_returned: 0,
                inert_attrs: InertStmtAttrs::default(),
                vendor_attrs: VendorStmtAttrs::default(),
                qn_msgtext: String::new(),
                qn_options: String::new(),
                current_command: 0,
            }),
        }
    }

    /// Returns a reference to the parent DBC handle.
    ///
    /// The returned reference is bound to `&self` so it cannot outlive this
    /// statement handle, and the parent DBC is guaranteed alive for at least
    /// that long because the DM frees all STMT handles before freeing their
    /// parent DBC.
    pub(crate) fn parent_dbc(&self) -> &DbcHandle {
        // SAFETY: `parent_dbc` is set at construction to a live `DbcHandle`
        // pointer (allocated by `handle_to_raw::<DbcHandle>`), is never
        // mutated, and the DBC outlives this STMT per the DM contract.
        unsafe { &*(self.parent_dbc as *const DbcHandle) }
    }

    /// Whether `raw` is exactly one of this statement's implicit descriptors.
    ///
    /// Those are allocated in `new`, never reassigned, rejected by `free_desc`
    /// with `HY017`, and freed only in `Drop`, so they are live for as long as
    /// `&self` is. A caller holding `&self` may dereference such a `raw`
    /// without the process-global `live_type` lookup. Explicit descriptors
    /// need the parent guard from `access_descriptor` instead.
    pub(crate) fn owns_implicit_desc(&self, raw: *mut c_void) -> bool {
        raw == self.ard || raw == self.apd || raw == self.ird || raw == self.ipd
    }
}

impl HasObjectType for StmtHandle {
    fn object_type_mut(&mut self) -> &mut HandleType {
        &mut self.object_type
    }
}

impl Drop for StmtHandle {
    fn drop(&mut self) {
        // Free the four implicit descriptors owned by this statement through the
        // centralized deallocation path so each one's object type is stamped
        // `Invalid` (use-after-free detection) rather than raw `Box::from_raw`.
        // These are never handed to `SQLFreeHandle` (they are implicit), so
        // dropping the statement is the single owner responsible for them.
        for raw in [self.ard, self.apd, self.ird, self.ipd] {
            unsafe { free_handle::<DescHandle>(raw) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{SQL_ATTR_CONNECTION_TIMEOUT, SQL_SUCCESS};
    use crate::api::set_connect_attr::sql_set_connect_attr_w;

    #[test]
    fn owns_implicit_desc_matches_only_this_statements_implicit_descriptors() {
        let mut h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let explicit = h.alloc_explicit_desc();
        let sibling = h.alloc_extra_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        let sibling = unsafe { crate::handles::handle_from_raw::<StmtHandle>(sibling) };

        for own in [h.ard(), h.apd(), h.ird(), h.ipd()] {
            assert!(stmt.owns_implicit_desc(own));
            assert!(!sibling.owns_implicit_desc(own));
        }
        assert!(!stmt.owns_implicit_desc(explicit));
        assert!(!stmt.owns_implicit_desc(std::ptr::null_mut()));
        assert!(!stmt.owns_implicit_desc(h.stmt));
    }

    #[test]
    fn implicit_descriptor_access_does_not_lock_parent() {
        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let _parent = stmt.parent_dbc().inner.lock().unwrap();
        for role in [
            StatementDescriptor::Ard,
            StatementDescriptor::Apd,
            StatementDescriptor::Ird,
            StatementDescriptor::Ipd,
        ] {
            let access = stmt.access_descriptor(role, role.implicit(stmt)).unwrap();
            assert!(access.parent.is_none());
            assert!(!access.is_explicit());
        }
    }

    #[test]
    fn explicit_descriptor_access_holds_parent_and_reresolves_after_free() {
        use crate::api::odbc_types::{SQL_ATTR_APP_PARAM_DESC, SQL_ATTR_APP_ROW_DESC};
        use std::sync::mpsc;

        for (role, attribute) in [
            (StatementDescriptor::Ard, SQL_ATTR_APP_ROW_DESC),
            (StatementDescriptor::Apd, SQL_ATTR_APP_PARAM_DESC),
        ] {
            let mut h = crate::test_support::TestHandles::with_env_dbc_stmt();
            let explicit = h.alloc_explicit_desc();
            assert_eq!(
                unsafe { crate::api::SQLSetStmtAttrW(h.stmt, attribute, explicit, 0) },
                SQL_SUCCESS
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let address = explicit.addr();
            std::thread::scope(|scope| {
                let (entered_tx, entered_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                scope.spawn(move || {
                    let access = stmt.access_descriptor(role, address as SqlHandle).unwrap();
                    assert!(access.is_explicit());
                    // Header setters must reuse this parent guard, not lock it twice.
                    assert_eq!(access.readers_through(true, true), Ok((false, false)));
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                });
                entered_rx.recv().unwrap();
                assert!(matches!(
                    stmt.parent_dbc().inner.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                release_tx.send(()).unwrap();
                assert_eq!(h.free_explicit_desc(explicit), SQL_SUCCESS);
            });
            let access = stmt.access_descriptor(role, explicit).unwrap();
            assert!(std::ptr::eq(&*access, unsafe {
                handle_from_raw::<DescHandle>(role.implicit(stmt))
            }));
        }
    }

    #[test]
    fn uncontended_operations_do_not_lock_cancellation_state() {
        use std::time::Duration;

        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stmt.trace.is_none());
        assert!(
            stmt.begin_operation()
                .unwrap()
                .finish_unless_cancelled()
                .unwrap()
        );
        std::thread::scope(|scope| {
            let state = stmt.cancel.lock().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                for _ in 0..1000 {
                    let mut operation = stmt.begin_operation().unwrap();
                    assert!(operation.finish_unless_cancelled().unwrap());
                    drop(stmt.begin_operation().unwrap());
                }
                tx.send(()).unwrap();
            });
            let completed = rx.recv_timeout(Duration::from_secs(2));
            drop(state);
            completed.unwrap();
        });
    }

    #[test]
    fn cancellation_racing_fast_completion_keeps_the_winning_outcome() {
        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        for _ in 0..128 {
            let mut operation = stmt.begin_operation().unwrap();
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let barrier = &barrier;
                let cancel = scope.spawn(move || {
                    barrier.wait();
                    stmt.cancel_operation().unwrap().interrupted
                });
                barrier.wait();
                let completed = operation.finish_unless_cancelled().unwrap();
                drop(operation);
                assert_eq!(cancel.join().unwrap(), !completed);
            });
            let mut next = stmt.begin_operation().unwrap();
            assert!(!stmt.cancel.lock().unwrap().requested);
            assert!(next.finish_unless_cancelled().unwrap());
        }
    }

    #[test]
    fn fast_operations_reject_poisoned_cancellation_state() {
        for active in [false, true] {
            let h = crate::test_support::TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
            let mut operation = stmt.begin_operation().unwrap();
            if !active {
                assert!(operation.finish_unless_cancelled().unwrap());
            }
            std::thread::scope(|scope| {
                assert!(
                    scope
                        .spawn(|| {
                            let _state = stmt.cancel.lock().unwrap();
                            panic!("poison cancellation state");
                        })
                        .join()
                        .is_err()
                );
            });
            if active {
                assert_eq!(
                    operation.finish_unless_cancelled(),
                    Err(odbc_types::SQL_ERROR)
                );
            } else {
                assert!(matches!(stmt.begin_operation(), Err(odbc_types::SQL_ERROR)));
            }
        }
    }

    #[test]
    fn operation_completion_wakes_queued_operations_without_cancellers() {
        use std::time::{Duration, Instant};

        for finish_explicitly in [false, true] {
            let h = crate::test_support::TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
            let mut operation = stmt.begin_operation().unwrap();
            std::thread::scope(|scope| {
                let (tx, rx) = std::sync::mpsc::channel();
                for _ in 0..3 {
                    let tx = tx.clone();
                    scope.spawn(move || {
                        let mut next = stmt.begin_operation().unwrap();
                        if finish_explicitly {
                            assert!(next.finish_unless_cancelled().unwrap());
                        }
                        drop(next);
                        tx.send(()).unwrap();
                    });
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                while stmt.cancel.lock().unwrap().operation_waiters != 3 {
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
                assert_eq!(stmt.cancel.lock().unwrap().waiters, 0);
                assert!(rx.try_recv().is_err());
                if finish_explicitly {
                    assert!(operation.finish_unless_cancelled().unwrap());
                }
                drop(operation);
                for _ in 0..3 {
                    rx.recv_timeout(Duration::from_secs(2)).unwrap();
                }
            });
            let state = stmt.cancel.lock().unwrap();
            assert_eq!(
                stmt.operation_state.load(Ordering::Acquire) & OPERATION_ACTIVE,
                0
            );
            assert_eq!(state.operation_waiters, 0);
        }
    }

    #[test]
    fn connection_timeout_reaches_existing_execution_children() {
        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        let mut operation = stmt.begin_operation().unwrap();
        let child = stmt.new_execution_cancel().unwrap();
        assert_eq!(child.cancel_timeout_secs(), Some(120));
        assert!(operation.finish_unless_cancelled().unwrap());
        assert_eq!(stmt.operation_state.load(Ordering::Acquire), 0);
        for (requested, effective) in [(2, 2), (3, 3), (0, 120)] {
            assert_eq!(
                unsafe {
                    sql_set_connect_attr_w(
                        h.dbc,
                        SQL_ATTR_CONNECTION_TIMEOUT,
                        requested as SqlPointer,
                        0,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(child.cancel_timeout_secs(), Some(effective));
            assert_eq!(stmt.operation_state.load(Ordering::Acquire), 0);
            let state = stmt.cancel.lock().unwrap();
            let mut fetch = stmt.begin_operation().unwrap();
            assert!(fetch.finish_unless_cancelled().unwrap());
            drop(state);
        }
        let fresh = stmt.new_execution_cancel().unwrap();
        assert_eq!(fresh.cancel_timeout_secs(), Some(120));
    }

    #[test]
    fn timeout_publication_does_not_wait_for_statement_state() {
        use std::time::Duration;

        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        let operation = stmt.begin_operation().unwrap();
        let child = stmt.new_execution_cancel().unwrap();
        std::thread::scope(|scope| {
            let state = stmt.inner.lock().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let rc = unsafe {
                    sql_set_connect_attr_w(
                        stmt.parent_dbc,
                        SQL_ATTR_CONNECTION_TIMEOUT,
                        2usize as SqlPointer,
                        0,
                    )
                };
                tx.send(rc).unwrap();
            });
            let result = rx.recv_timeout(Duration::from_secs(2));
            drop(state);
            assert_eq!(result.unwrap(), SQL_SUCCESS);
        });
        assert_eq!(child.cancel_timeout_secs(), Some(2));
        drop(operation);
    }

    #[test]
    fn timeout_publication_updates_healthy_statements_after_poison() {
        let mut h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let extra = h.alloc_extra_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        let healthy = unsafe { crate::handles::handle_from_raw::<StmtHandle>(extra) };
        let child = healthy.new_execution_cancel().unwrap();
        std::thread::scope(|scope| {
            assert!(
                scope
                    .spawn(|| {
                        let _state = stmt.cancel.lock().unwrap();
                        panic!("poison cancellation state");
                    })
                    .join()
                    .is_err()
            );
        });
        assert_eq!(
            unsafe {
                sql_set_connect_attr_w(h.dbc, SQL_ATTR_CONNECTION_TIMEOUT, 7usize as SqlPointer, 0)
            },
            odbc_types::SQL_ERROR
        );
        assert_eq!(child.cancel_timeout_secs(), Some(7));
        assert_eq!(stmt.parent_dbc().connection_timeout(), 7);
        assert!(
            !stmt
                .parent_dbc()
                .inner
                .lock()
                .unwrap()
                .diag_records
                .is_empty()
        );
        stmt.cancel.clear_poison();
    }

    #[test]
    fn cancellation_bookkeeping_does_not_wait_for_connection_state() {
        use std::time::Duration;

        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        std::thread::scope(|scope| {
            let dbc_state = stmt.parent_dbc().inner.lock().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let mut operation = stmt.begin_operation().unwrap();
                assert!(operation.finish_unless_cancelled().unwrap());
                drop(operation);
                drop(stmt.cancel_operation().unwrap());
                tx.send(()).unwrap();
            });
            let completed = rx.recv_timeout(Duration::from_secs(2));
            drop(dbc_state);
            completed.unwrap();
        });
    }

    #[test]
    fn concurrent_cancellers_serialize_cleanup_and_exclude_new_operations() {
        use std::time::{Duration, Instant};
        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        let operation = stmt.begin_operation().unwrap();
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut releases = Vec::new();
            for id in 0..2 {
                let tx = tx.clone();
                let (release, released) = std::sync::mpsc::channel();
                releases.push(release);
                scope.spawn(move || {
                    let cancellation = stmt.cancel_operation().unwrap();
                    tx.send(id).unwrap();
                    released.recv_timeout(Duration::from_secs(2)).unwrap();
                    drop(cancellation);
                });
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while stmt.cancel.lock().unwrap().waiters != 2 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            scope.spawn(move || {
                let _next = stmt.begin_operation().unwrap();
                tx.send(2).unwrap();
            });
            while stmt.cancel.lock().unwrap().operation_waiters != 1 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            drop(operation);
            let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(first < 2);
            assert!(rx.recv_timeout(Duration::from_millis(25)).is_err());
            releases[first].send(()).unwrap();
            let second = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(second < 2);
            assert!(rx.recv_timeout(Duration::from_millis(25)).is_err());
            releases[second].send(()).unwrap();
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        });
    }

    #[test]
    fn cancellation_waits_for_operation_cleanup_without_holding_statement_locks() {
        use std::time::{Duration, Instant};
        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { crate::handles::handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        let _server = crate::test_support::connect_mock_server(
            dbc,
            "SELECT 1",
            mssql_mock_tds::QueryResponse::select_one().with_delay(Duration::from_millis(100)),
        );
        let operation = stmt.begin_operation().unwrap();
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let cancel = scope.spawn(move || {
                let cancellation = stmt.cancel_operation().unwrap();
                assert!(cancellation.interrupted);
                tx.send(()).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !stmt.cancel.lock().unwrap().requested {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            // A cancellation before token publication must reach this request.
            let handle = stmt.new_execution_cancel().unwrap();
            let mut client = dbc.inner.lock().unwrap().wire.take_lease_for_test(h.stmt);
            let result = dbc.runtime.block_on(client.execute(
                "SELECT 1".to_string(),
                mssql_tds::connection::tds_client::ExecuteOptions::new().cancel(&handle),
            ));
            assert!(matches!(result, Err(TdsError::OperationCancelledError(_))));
            assert!(dbc.return_lease(client, crate::handles::wire::LeaseReturn::Release));
            assert!(rx.try_recv().is_err());
            drop(stmt.inner.lock().unwrap());
            drop(stmt.parent_dbc().inner.lock().unwrap());
            drop(operation);
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            cancel.join().unwrap();
        });
        let next = stmt.begin_operation().unwrap();
        let fresh = stmt.new_execution_cancel().unwrap();
        assert!(!stmt.cancel.lock().unwrap().requested);
        let mut client = dbc.inner.lock().unwrap().wire.take_lease_for_test(h.stmt);
        dbc.runtime.block_on(async {
            client
                .execute(
                    "SELECT 1".to_string(),
                    mssql_tds::connection::tds_client::ExecuteOptions::new().cancel(&fresh),
                )
                .await
                .unwrap();
            client.close_query().await.unwrap();
        });
        assert!(dbc.return_lease(client, crate::handles::wire::LeaseReturn::Release));
        drop(next);
    }
    use crate::api::odbc_types::{SQL_C_CHAR, SQL_C_SLONG, SQL_WVARCHAR};
    use crate::handles::desc::{DescHeader, DescKind};
    use mssql_tds::test_client_support::int_columns;

    /// Pins the classification itself. Both checks below are relative to
    /// `HONOURED_INERT_STMT_ATTRS`, so dropping an entry keeps them green
    /// while `SQLSetStmtAttrW` starts reporting that attribute as "stored
    /// without effect" at the default trace level — the false claim the split
    /// exists to prevent. Each entry here is justified by a consumer:
    ///
    /// - `SQL_ATTR_NOSCAN` — `InertStmtAttrs::noscan`, read by `prepare`,
    ///   `exec_direct` and `execute`.
    ///
    /// Removing a consumer means moving its attribute out of the list here,
    /// not just deleting the call site.
    #[test]
    fn the_honoured_inert_attributes_are_exactly_the_consumed_ones() {
        let mut expected = vec![odbc_types::SQL_ATTR_NOSCAN];
        let mut actual = HONOURED_INERT_STMT_ATTRS.to_vec();
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(
            actual, expected,
            "the honoured set changed; a removal here makes SQLSetStmtAttrW \
             claim a consumed attribute was ignored"
        );
    }

    /// `SQLSetStmtAttrW` reports a stored attribute as "without effect" only
    /// when nothing reads it back, and that claim is emitted at `warn`, which
    /// is visible at the default trace level. A typo here, or an attribute
    /// gaining a consumer without being listed, would make the driver assert
    /// something false to every application that sets it.
    #[test]
    fn every_honoured_inert_attribute_is_part_of_the_inert_set() {
        for attribute in HONOURED_INERT_STMT_ATTRS {
            assert!(
                INERT_STMT_ATTRS.iter().any(|(id, _)| id == attribute),
                "honoured attribute {attribute} is not in INERT_STMT_ATTRS"
            );
            assert!(
                InertStmtAttrs::is_honoured(*attribute),
                "is_honoured disagrees with HONOURED_INERT_STMT_ATTRS for {attribute}"
            );
        }
    }

    /// The complement must stay non-empty, otherwise the "stored without
    /// effect" branch is dead and the diagnostic it exists to give is gone.
    #[test]
    fn some_inert_attributes_are_still_genuinely_ignored() {
        let ignored = INERT_STMT_ATTRS
            .iter()
            .filter(|(id, _)| !InertStmtAttrs::is_honoured(*id))
            .count();
        assert!(
            ignored > 0,
            "no attribute is reported as stored-without-effect"
        );
        assert_eq!(
            ignored,
            INERT_STMT_ATTRS.len() - HONOURED_INERT_STMT_ATTRS.len(),
            "the honoured list must be a subset of the inert set, without duplicates"
        );
    }

    /// The "stored without effect" report is latched per attribute, not once
    /// for the category. That arm returns `SQL_SUCCESS` with no diagnostic, so
    /// the trace line is the only channel saying the attribute was ignored;
    /// sharing one latch would silence the first report of every attribute
    /// after the first.
    #[test]
    fn each_ignored_attribute_is_reported_once_in_its_own_right() {
        let first = odbc_types::SQL_ATTR_ASYNC_ENABLE;
        let second = odbc_types::SQL_ATTR_RETRIEVE_DATA;
        assert!(!InertStmtAttrs::is_honoured(first));
        assert!(!InertStmtAttrs::is_honoured(second));

        assert!(InertStmtAttrs::claim_ignored_report(first), "first report");
        assert!(
            !InertStmtAttrs::claim_ignored_report(first),
            "a repeat of the same attribute must stay quiet"
        );
        assert!(
            InertStmtAttrs::claim_ignored_report(second),
            "a different ignored attribute must still be reported once"
        );
        assert!(
            !InertStmtAttrs::claim_ignored_report(second),
            "a repeat of the second attribute must stay quiet too"
        );
    }

    fn binding(column_number: SqlUSmallInt, target_type: SqlSmallInt) -> ColumnBinding {
        ColumnBinding {
            column_number,
            target_type,
            // A non-null sentinel: `data_ptr.is_null()` is this driver's
            // "unbound" signal (`ColumnBinding::from_record`), so a genuine
            // binding under test must use a non-null value here.
            target_value_ptr: 0x1 as SqlPointer,
            buffer_length: 0,
            strlen_or_ind_ptr: std::ptr::null_mut(),
            octet_length_ptr: std::ptr::null_mut(),
        }
    }

    /// Runs `f` against a fresh, empty ARD-shaped `DescState`.
    fn with_ard_state(f: impl FnOnce(&mut DescState)) {
        let mut state = DescState {
            diag_records: Default::default(),
            header: DescHeader::default(),
            records: Vec::new(),
            data_classification: None,
        };
        f(&mut state);
    }

    fn with_state(f: impl FnOnce(&mut StmtState)) {
        let handle = StmtHandle::new(std::ptr::null_mut(), 0);
        let mut state = handle.inner.lock().unwrap();
        f(&mut state);
    }

    #[test]
    fn buffered_phase_completes_only_when_remaining_params_stream() {
        let mut buffered = DaeParam::unbounded(0, std::ptr::null_mut(), None);
        buffered.set_buffered(true);
        let streamed = DaeParam::unbounded(1, std::ptr::null_mut(), None);
        let mut dae = DaeState::for_test(vec![buffered, streamed], None);

        assert!(!dae.buffered_phase_complete());
        dae.cursor = Some(0);
        assert!(!dae.buffered_phase_complete());
        dae.cursor = Some(1);
        assert!(dae.buffered_phase_complete());
        dae.cursor = Some(2);
        assert!(!dae.buffered_phase_complete());
    }

    #[test]
    fn false_tvp_row_marker_skips_the_rest_of_its_tokens() {
        let mut row_control = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 0,
            },
        );
        row_control.set_buffered(true);
        let mut cell =
            DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(DaeTarget::TvpCell {
                tvp_index: 0,
                row_index: 0,
                column_index: 0,
            });
        cell.set_buffered(true);
        let next_param = DaeParam::unbounded(1, std::ptr::null_mut(), None);
        let mut dae = DaeState::for_test(
            vec![
                row_control.clone(),
                cell,
                row_control.clone().with_target(DaeTarget::TvpRowControl {
                    tvp_index: 0,
                    row_index: 1,
                }),
                row_control.with_target(DaeTarget::TvpCell {
                    tvp_index: 0,
                    row_index: 1,
                    column_index: 0,
                }),
                DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
                    DaeTarget::TvpRowControl {
                        tvp_index: 0,
                        row_index: 2,
                    },
                ),
                next_param,
            ],
            Some(0),
        );

        dae.advance_past_tvp(0);

        assert_eq!(dae.cursor, Some(5));
        assert_eq!(dae.current_param().unwrap().bound_index, 1);
    }

    #[test]
    fn tvp_batches_cannot_exceed_the_declared_total_row_capacity() {
        let mut row_control = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 2,
            },
        );
        row_control.binding.column_size = 2;
        let mut dae = DaeState::for_test(vec![row_control], Some(0));

        assert_eq!(
            dae.stage_tvp_batch(0, 2, 1),
            Err(TvpBatchStageError::CapacityExceeded)
        );
        assert!(dae.tvp_staging.is_empty());
    }

    #[test]
    fn tvp_batches_cannot_exceed_the_focused_array_capacity() {
        let mut row_control = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 0,
            },
        );
        row_control.binding.column_size = 2;
        let mut dae = DaeState::for_test(vec![row_control], Some(0));

        assert_eq!(
            dae.stage_tvp_batch(0, 0, 3),
            Err(TvpBatchStageError::CapacityExceeded)
        );
        assert!(dae.tvp_staging.is_empty());
    }

    #[test]
    fn begin_streaming_phase_transcodes_only_streamed_params_and_parks_client() {
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let mut buffered = DaeParam::unbounded(0, std::ptr::null_mut(), None);
        buffered.set_buffered(true);
        let streamed = DaeParam::unbounded(1, std::ptr::null_mut(), None)
            .with_binding_types(SQL_C_CHAR, SQL_WVARCHAR);
        let mut dae = DaeState::for_test(vec![buffered, streamed], Some(1));
        dae.deferred = true;

        dae.begin_streaming_phase(
            WireLease::detached_for_test(tds_client_from_tokens(Vec::new()), std::ptr::null_mut()),
            SqlCollation::default(),
        );

        assert!(!dae.deferred);
        assert!(dae.params[0].transcode.is_none());
        assert!(dae.params[1].transcode.is_some());
        assert!(dae.checkout_client().is_some());
        assert!(dae.call_in_flight);
    }

    /// Grows `state` to `column_number` records (if needed) and writes
    /// `binding` into the one at that position — the same two-step shape
    /// `sql_bind_col_safe` uses.
    fn bind(state: &mut DescState, binding: ColumnBinding) {
        let column_number = binding.column_number;
        let target_count = state.records.len().max(usize::from(column_number));
        state.set_record_count(target_count, DescKind::AppRow);
        let record = state
            .record_mut(SqlSmallInt::try_from(column_number).unwrap())
            .expect("just grew the record list to include this column_number");
        binding.write_to_record(record);
    }

    /// A column can only be bound once, so rebinding overwrites the same
    /// record in place rather than adding a second one — otherwise the fetch
    /// loop would write the column twice, once through a stale pointer.
    #[test]
    fn rebinding_a_column_replaces_its_entry() {
        with_ard_state(|s| {
            bind(s, binding(1, SQL_C_SLONG));
            bind(s, binding(2, SQL_C_SLONG));
            bind(s, binding(1, SQL_C_CHAR));

            let bindings = ColumnBinding::all_from_ard_state(s);
            assert_eq!(bindings.len(), 2);
            let first = bindings.iter().find(|b| b.column_number == 1).unwrap();
            assert_eq!(first.target_type, SQL_C_CHAR);
        });
    }

    /// Unbinding one column (a null `data_ptr`, `SQLBindCol`'s own
    /// null-pointer-unbinds convention) leaves the others in place.
    #[test]
    fn clearing_one_binding_leaves_the_others() {
        with_ard_state(|s| {
            bind(s, binding(1, SQL_C_SLONG));
            bind(s, binding(2, SQL_C_SLONG));
            s.record_mut(1).unwrap().data_ptr = std::ptr::null_mut();

            let bindings = ColumnBinding::all_from_ard_state(s);
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0].column_number, 2);
            // Unbinding a column that was never bound (no record yet) is a
            // no-op, not a panic — record_mut(99) is simply None.
            assert!(s.record_mut(99).is_none());
        });
    }

    /// SQLFreeStmt(SQL_UNBIND) drops every binding by nulling every record's
    /// `data_ptr`.
    #[test]
    fn clearing_all_bindings_empties_the_table() {
        with_ard_state(|s| {
            bind(s, binding(1, SQL_C_SLONG));
            bind(s, binding(2, SQL_C_SLONG));
            for record in &mut s.records {
                record.data_ptr = std::ptr::null_mut();
            }
            assert!(ColumnBinding::all_from_ard_state(s).is_empty());
        });
    }

    /// The fill loop reads a forward-only cursor, so it depends on this order
    /// rather than re-establishing it; an application may bind in any order —
    /// guaranteed here by `all_from_ard_state` walking records by position,
    /// not by insertion order.
    #[test]
    fn bindings_stay_ordered_by_column_however_they_were_bound() {
        with_ard_state(|s| {
            for col in [5, 1, 3, 2, 4] {
                bind(s, binding(col, SQL_C_SLONG));
            }
            let cols: Vec<_> = ColumnBinding::all_from_ard_state(s)
                .iter()
                .map(|b| b.column_number)
                .collect();
            assert_eq!(cols, vec![1, 2, 3, 4, 5]);

            // A rebind replaces in place and keeps the order.
            bind(s, binding(3, SQL_C_CHAR));
            let bindings = ColumnBinding::all_from_ard_state(s);
            let cols: Vec<_> = bindings.iter().map(|b| b.column_number).collect();
            assert_eq!(cols, vec![1, 2, 3, 4, 5]);
            assert_eq!(bindings[2].target_type, SQL_C_CHAR);
        });
    }

    /// A fresh ARD has no records at all, which is what makes an unbound
    /// fetch legal.
    #[test]
    fn a_fresh_statement_has_no_bindings() {
        with_ard_state(|s| {
            assert!(ColumnBinding::all_from_ard_state(s).is_empty());
        });
        let handle = StmtHandle::new(std::ptr::null_mut(), 0);
        let ard = unsafe { crate::handles::handle_from_raw::<DescHandle>(handle.ard) };
        assert!(ard.inner.lock().unwrap().header.bind_offset_ptr.is_null());
    }

    #[test]
    fn beginning_a_row_discards_the_previous_buffered_get_data_row() {
        with_state(|s| {
            s.buffered_get_data_row = Some(BufferedGetDataRow {
                values: vec![Some(ColumnValues::Int(1))],
                variant_bases: vec![Some(TdsDataType::Int4)],
                consumed: 0,
                wire_deferred: false,
                next_row_parked: false,
            });

            s.begin_row();

            assert!(s.row_positioned);
            assert!(s.buffered_get_data_row.is_none());
        });
    }

    #[test]
    fn beginning_result_set_caches_utf16_column_names() {
        with_state(|s| {
            let mut metadata = int_columns(2);
            metadata[0].column_name = "alpha".to_string();
            metadata[1].column_name = "beta\u{1f642}".to_string();

            s.begin_result_set(metadata);

            assert_eq!(
                s.column_names_utf16,
                vec![
                    "alpha".encode_utf16().collect::<Vec<_>>(),
                    "beta\u{1f642}".encode_utf16().collect::<Vec<_>>(),
                ]
            );
        });
    }

    #[test]
    fn clearing_result_metadata_clears_cached_column_names() {
        with_state(|s| {
            let mut metadata = int_columns(1);
            metadata[0].column_name = "value".to_string();
            s.begin_result_set(metadata);

            s.clear_result_metadata();

            assert!(s.column_metadata.is_empty());
            assert!(s.column_names_utf16.is_empty());
            assert!(!s.has_json_columns);
        });
    }

    #[test]
    fn result_metadata_cache_tracks_json_columns() {
        with_state(|s| {
            let mut json_meta = int_columns(2);
            json_meta[1].data_type = TdsDataType::Json;
            s.begin_result_set(json_meta);
            assert!(s.has_json_columns);

            s.begin_result_set(int_columns(2));
            assert!(!s.has_json_columns);

            let mut json_again = int_columns(1);
            json_again[0].data_type = TdsDataType::Json;
            s.begin_result_set(json_again);
            assert!(s.has_json_columns);

            s.clear_result_metadata();
            assert!(!s.has_json_columns);
        });
    }

    #[test]
    fn prefetched_plp_wire_spans_application_calls() {
        let mut stream = ActivePlpStream::new(1, PlpEncoding::SingleByteText, None);
        stream.set_prefetched_wire(vec![1, 2, 3, 4, 5, 6], 6, 8, Some(14), true);

        let mut first = [0; 2];
        assert_eq!(
            stream.read_prefetched_wire(&mut first),
            Some((2, false, Some(14), 10))
        );
        assert_eq!(first, [1, 2]);

        let mut second = [0; 8];
        assert_eq!(
            stream.read_prefetched_wire(&mut second),
            Some((4, true, Some(14), 14))
        );
        assert_eq!(&second[..4], &[3, 4, 5, 6]);
        assert_eq!(
            stream.read_prefetched_wire(&mut second),
            Some((0, true, Some(14), 14))
        );
        stream.take_prefetch_buffer();
        assert_eq!(stream.read_prefetched_wire(&mut second), None);
    }

    #[test]
    fn restored_source_prefix_preserves_prefetched_tail_and_accounting() {
        let mut stream = ActivePlpStream::new(1, PlpEncoding::Utf16Text, None);
        stream.set_prefetched_wire(
            vec![0x00, 0xd8, 0x3d, 0xd8, 0x00, 0xde],
            6,
            8,
            Some(14),
            true,
        );
        assert_eq!(
            stream.read_prefetched_wire(&mut [0; 4]),
            Some((4, false, Some(14), 12))
        );
        stream.restore_source_prefix(&[0x3d, 0xd8], 12, Some(14), false);
        let mut output = [0; 4];
        assert_eq!(
            stream.read_prefetched_wire(&mut output),
            Some((4, true, Some(14), 14))
        );
        assert_eq!(output, [0x3d, 0xd8, 0x00, 0xde]);
    }

    #[test]
    fn restored_source_prefix_preserves_unknown_length_without_a_prefetched_tail() {
        let mut stream = ActivePlpStream::new(
            1,
            PlpEncoding::Utf8Text,
            Some(mssql_tds::encoding_rs::UTF_8.into()),
        );
        stream.restore_source_prefix(&[0xf0], 2, None, false);
        let mut output = [0; 4];
        assert_eq!(
            stream.read_prefetched_wire(&mut output),
            Some((1, false, None, 2))
        );
        assert_eq!(output[0], 0xf0);
        assert_eq!(stream.read_prefetched_wire(&mut output), None);
    }

    #[test]
    fn prefetched_plp_wire_preserves_unknown_length_and_incomplete_tail() {
        let mut stream = ActivePlpStream::new(1, PlpEncoding::SingleByteText, None);
        stream.set_prefetched_wire(vec![7, 8, 9], 2, 5, None, false);

        let mut probe = [];
        assert_eq!(
            stream.read_prefetched_wire(&mut probe),
            Some((0, false, None, 5))
        );

        let mut output = [0; 4];
        assert_eq!(
            stream.read_prefetched_wire(&mut output),
            Some((2, false, None, 7))
        );
        assert_eq!(&output[..2], &[7, 8]);
        assert_eq!(stream.read_prefetched_wire(&mut output), None);
    }

    /// A stream opened after another was retired mid-value reuses its
    /// allocations but none of its carry, source, read-ahead, or decoder
    /// state, and a buffer grown past the retention limit is freed.
    #[test]
    fn reopened_plp_streams_reuse_allocations_but_start_empty() {
        let utf8 = Some(mssql_tds::encoding_rs::UTF_8.into());
        with_state(|s| {
            let stream = s.open_plp_stream(1, PlpEncoding::Utf8Text, utf8);
            stream
                .pending_bytes
                .resize(MAX_RETAINED_PLP_BUFFER_BYTES + 1, b'x');
            stream.pending_units.extend_from_slice(&[0x41; 8]);
            stream.pending_loss_ranges.push(0..2);
            stream.pending_narrow_source = Some((b"source".to_vec(), 1));
            stream.pending_byte = Some(1);
            stream.pending_high_surrogate = Some(0xd800);
            stream.pending_bytes_utf16 = true;
            stream.pending_bytes_encoding = ClientEncoding::for_code_page(1252).unwrap();
            stream.set_prefetched_wire(vec![1, 2, 3], 3, 0, Some(10), false);
            let wire = stream.prefetched_wire.as_ptr();
            stream.set_prefetch_error(TdsError::Io(std::io::Error::other("stale")));
            stream.ensure_narrow_decoder();
            let decoder = stream.narrow_decoder.as_mut().unwrap();
            let (result, ..) = decoder.decode_to_utf8(b"\xe3", &mut [0; 8], false);
            assert_eq!(result, mssql_tds::encoding_rs::CoderResult::InputEmpty);
            assert!(decoder.has_pending_narrow_character());
            let units = stream.pending_units.as_ptr();
            let ranges = stream.pending_loss_ranges.as_ptr();

            let next = s.open_plp_stream(2, PlpEncoding::SingleByteText, utf8);
            assert_eq!(next.column, 2);
            assert_eq!(next.pending_units.as_ptr(), units);
            assert_eq!(next.pending_loss_ranges.as_ptr(), ranges);
            assert_eq!(next.pending_bytes.capacity(), 0);
            assert!(next.encode_scratch.capacity() >= b"source".len());
            assert!(next.pending_bytes.is_empty());
            assert!(next.pending_units.is_empty());
            assert!(next.pending_loss_ranges.is_empty());
            assert!(next.pending_narrow_source.is_none());
            assert_eq!(
                (next.pending_byte, next.pending_high_surrogate),
                (None, None)
            );
            assert!(!next.pending_bytes_utf16);
            assert!(next.pending_bytes_encoding.is_utf8());
            assert!(next.take_prefetch_error().is_none());
            assert_eq!(next.read_prefetched_wire(&mut [0; 4]), None);
            // Read-ahead takes over the stream's buffer and hands the old one back.
            let replaced = next.set_prefetched_wire(vec![4, 5], 2, 0, Some(2), true);
            assert_eq!(replaced.as_ptr(), wire);
            assert!(replaced.is_empty());
            assert!(next.narrow_decoder.is_none());
            next.ensure_narrow_decoder();
            assert!(!next.narrow_decoder_finished);
            let mut output = [0; 8];
            let decoder = next.narrow_decoder.as_mut().unwrap();
            assert!(!decoder.has_pending_narrow_character());
            // The abandoned lead byte would have completed U+3042 here.
            let (_, read, written, _) = decoder.decode_to_utf8(b"\x81\x82", &mut output, true);
            assert_eq!(&output[..written], "\u{fffd}\u{fffd}".as_bytes());
            assert_eq!(read, 2);
        });
    }
}
