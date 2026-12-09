// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::connection::bulk_copy::{BulkCopyOptions, BulkLoadRow, ResolvedColumnMapping};
use crate::connection::bulk_copy_state::ATTENTION_TIMEOUT_SECONDS;
use crate::connection::client_context::{ClientContext, ExecutionColumnEncryptionSetting};
use crate::connection::mars::{
    ActiveRequestToken, CachedDescribe, EnvFields, InternalTransactionClaim, MarsConnection,
    RequestInterval, ResetCarrierGuard,
};
use crate::connection::session_recovery::{RecoveryContext, SessionRecoveryData};
use crate::connection::transport::any_transport::AnyTransport;
use crate::connection::transport::network_transport::{NetworkTransport, SmpSettlement};
use crate::connection::transport::smp::SmpMultiplexer;
use crate::connection_provider::tds_connection_provider::ConnectionParts;
use crate::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata;
use crate::datatypes::encoder::GenericEncoder;
use crate::datatypes::row_writer::{DefaultRowWriter, DiscardRowWriter, RowWriter};
use crate::datatypes::sql_string::SqlString;
use crate::datatypes::sql_tvp::TVP_END_TOKEN;
use crate::datatypes::sqldatatypes::TdsDataType;
use crate::datatypes::sqltypes::SqlType;
use crate::datatypes::tds_value_serializer::{PLP_NULL, PLP_TERMINATOR, PLP_UNKNOWN_LEN};
use crate::error::Error::UsageError;
use crate::error::{SqlErrorInfo, SqlInfoMessage};
use crate::io::packet_writer::{PacketWriter, SuspendedMessage, TdsPacketWriter};
use crate::message::bulk_load::{StreamingBulkLoadWriter, build_insert_bulk_command};
use crate::message::messages::{PacketType, ResetConnectionMode};
use crate::message::parameters::rpc_parameters::{
    RequestText, RpcParameter, StatusFlags, StreamedSqlType, build_parameter_list_string,
};
use crate::message::rpc::{RpcProcs, RpcType, SqlRpc, ValueBinding, write_rpc_value};
use crate::message::transaction_management::{
    CreateTxnParams, TransactionIsolationLevel, TransactionManagementRequest,
    TransactionManagementType,
};
use crate::query::result::ReturnValue;
use crate::token::data_classification::{DataClassificationMetadata, DataClassificationVersion};
use crate::token::parsers::data_classification_parser::is_classification_error;
use crate::token::tokens::is_unreadable_token_error;
use crate::token::tokens::{EnvChangeContainer, EnvChangeToken, SessionStateToken, SqlCollation};
use crate::{
    connection::execution_context::{ALREADY_EXECUTING_ERROR, ExecutionContext},
    datatypes::column_values::ColumnValues,
    handler::handler_factory::NegotiatedSettings,
    io::token_stream::{
        ColumnPolicy, ParserContext, PlpPauseState, RowHeader, RowPauseState, RowReadResult,
    },
    message::{batch::SqlBatch, messages::Request},
    token::tokens::{
        ColMetadataToken, CurrentCommand, DoneStatus, DoneToken, EnvChangeTokenSubType, Tokens,
    },
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroU32;
use tracing::{debug, error, info, instrument, warn};

pub use crate::connection::mars::{
    DEFAULT_MARS_SESSION_CACHE_CAPACITY, MarsHandle, MarsSessionLease, TdsRequest,
};

use crate::{
    core::{CancelHandle, NegotiatedEncryptionSetting, TdsResult},
    query::metadata::ColumnMetadata,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::OwnedRwLockReadGuard;

mod always_encrypted;
mod bulk_load;
mod diagnostics;
mod execute;
mod lifecycle;
mod prepared;
mod prepared_batch;
mod response;
mod rows;
mod stored_procedure;
mod streamed;
mod streamed_tvp;
mod transactions;

/// Prefix for the synthetic parameter names given to positional stored-procedure
/// parameters when building the `sp_describe_parameter_encryption` request.
/// Positional arguments have no caller-supplied name, so they are declared as
/// `@ce_pos_0`, `@ce_pos_1`, ... in the describe `EXEC`. These names exist only
/// in the describe request; the real RPC still sends the parameters unnamed.
const SYNTHETIC_POSITIONAL_PARAM_PREFIX: &str = "ce_pos_";

/// Server error severity/class at or above which the connection is fatally
/// broken and must not be reused. Mirrors msodbcsql's `MINFATALERR`: a token
/// with `severity >= 20` marks the transport dead so a pool checkout discards
/// it, even if the socket is still readable.
const FATAL_ERROR_SEVERITY: u8 = 20;

/// Most ERROR tokens kept for one failed statement under
/// [`BatchErrorMode::Continue`] before its DONE. A real statement sends a few;
/// the run is fed by the server, so past this the server is treated as
/// misbehaving and the connection retired.
const MAX_ERRORS_PER_FAILED_STATEMENT: usize = 1_000;

/// Most text, in bytes, kept across one failed statement's errors: message,
/// server and procedure names. A SQL Server message is at most 2,048
/// characters, so this admits [`MAX_ERRORS_PER_FAILED_STATEMENT`] full-length
/// messages, while a server sending messages near the 65,535-unit protocol
/// limit is stopped long before the count is reached.
const MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT: usize = 8 * 1024 * 1024;

/// Most tokens read after a statement error under [`BatchErrorMode::Continue`]
/// before its DONE. Well above [`MAX_ERRORS_PER_FAILED_STATEMENT`], so a valid
/// statement that also sends many messages is not rejected.
const MAX_TOKENS_AFTER_STATEMENT_ERROR: u32 = 100_000;

/// How long a failed statement's completion waits for the rest of its
/// procedure before leaving it to `advance`: msodbcsql's `DEFAULT_ASYNC_TIMEOUT`
/// look-ahead (`OnDone` in `sqlctokn.cpp`, `TdsParser.h`).
const PROCEDURE_TAIL_WAIT: Duration = Duration::from_secs(1);

/// The tokens that end a procedure after one of its statements failed, and the
/// connection state that can arrive among them.
fn is_procedure_tail_token(kind: u8) -> bool {
    use crate::token::tokens::TokenType;
    [
        TokenType::ReturnStatus,
        TokenType::DoneProc,
        TokenType::Done,
        TokenType::EnvChange,
        TokenType::SessionState,
    ]
    .into_iter()
    .any(|tail| tail as u8 == kind)
}

/// Statement errors skipped by a [`TdsClient::close_query`] drain under
/// [`BatchErrorMode::Continue`]. A batch can hold any number of failing
/// statements, so the errors kept for the caller are bounded like one failed
/// statement's: the first ones that fit both [`MAX_ERRORS_PER_FAILED_STATEMENT`]
/// and [`MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT`]. The rest are only counted,
/// and the drain goes on, because it must reach the end of the batch to leave
/// the connection usable.
#[derive(Default)]
struct SkippedErrors {
    errors: Vec<SqlErrorInfo>,
    bytes: usize,
    dropped: usize,
}

impl SkippedErrors {
    fn keep(&mut self, errors: Vec<SqlErrorInfo>) {
        for error in errors {
            let bytes = TdsClient::error_text_bytes(&error);
            // Once one is dropped, so is every later one: the caller gets a
            // prefix of the batch's errors, never a gap in the middle.
            if self.dropped == 0
                && self.errors.len() < MAX_ERRORS_PER_FAILED_STATEMENT
                && self.bytes + bytes <= MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT
            {
                self.bytes += bytes;
                self.errors.push(error);
            } else {
                self.dropped += 1;
            }
        }
    }

    /// The kept errors as one [`SqlServerError`](crate::error::Error::SqlServerError).
    /// Errors past the bounds cannot be returned, so their loss is logged.
    fn into_error(self) -> crate::error::Error {
        if self.dropped > 0 {
            warn!(
                kept = self.errors.len(),
                dropped = self.dropped,
                "close_query returns only the first statement errors skipped during its drain"
            );
        }
        crate::error::Error::from_sql_errors(self.errors)
    }
}

/// Budget for withdrawing a request, independent of the request's own timeout.
///
/// `remaining_request_timeout` is `None` whenever `SQL_ATTR_QUERY_TIMEOUT` is 0,
/// and inheriting that would block the caller forever on a server that never
/// acknowledges the withdrawal. Matches msodbcsql's `DEFAULT_CANCEL_TIMEOUT`.
const CANCEL_TIMEOUT_SECS: u32 = 120;

/// Derived rather than converted, so the budget cannot degrade to unbounded.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(CANCEL_TIMEOUT_SECS as u64);

/// Budget for the ignore packet itself, strictly below [`CANCEL_TIMEOUT`].
///
/// A timed-out write may leave a partial packet, so its suspended state directs
/// the caller to retire the transport without another write or TLS shutdown.
const CANCEL_WRITE_TIMEOUT_SECS: u32 = CANCEL_TIMEOUT_SECS / 2;

#[derive(Debug)]
enum Withdrawal {
    /// Ignore packet sent and the server's DONE consumed.
    Done,
    /// Nothing attempted: no stream left to resynchronize, so not an error.
    ConnectionAlreadyDead,
    /// Neither complete nor retracted; the transport must go.
    Failed(crate::error::Error),
    /// The ignore write was dropped mid-flight, so the transport must go
    /// *without* another write on the stream.
    WriteAbandoned(crate::error::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::connection) enum CommandTimeoutBudget {
    None,
    Remaining(NonZeroU32),
    Exhausted,
}

/// A command timeout resolved after connection recovery, ready for request I/O.
///
/// Holds one `Option<NonZeroU32>` (niche-optimized to a bare `u32`) so the
/// seconds and the deadline it derives can never disagree; `None` is no
/// deadline (infinite).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::connection) struct ResolvedCommandTimeout {
    seconds: Option<NonZeroU32>,
}

impl ResolvedCommandTimeout {
    /// The timeout in whole seconds, or `None` for no deadline.
    pub(in crate::connection) fn seconds(self) -> Option<u32> {
        self.seconds.map(NonZeroU32::get)
    }

    /// The timeout as a [`Duration`] deadline, or `None` for no deadline.
    pub(in crate::connection) fn duration(self) -> Option<Duration> {
        self.seconds
            .map(|seconds| Duration::from_secs(u64::from(seconds.get())))
    }
}

impl CommandTimeoutBudget {
    /// Resolves the post-recovery budget into the timeout used by request I/O.
    ///
    /// `None`/`Remaining` become no-deadline / the remaining positive seconds;
    /// `Exhausted` is rejected here so a spent budget can never enter the
    /// `0 == infinite` path.
    ///
    /// # Errors
    /// Returns [`TimeoutError`](crate::error::Error::TimeoutError) when recovery
    /// consumed the whole command-timeout budget.
    pub(in crate::connection) fn into_timeout(self) -> TdsResult<ResolvedCommandTimeout> {
        match self {
            Self::None => Ok(ResolvedCommandTimeout { seconds: None }),
            Self::Remaining(seconds) => Ok(ResolvedCommandTimeout {
                seconds: Some(seconds),
            }),
            Self::Exhausted => Err(crate::error::Error::TimeoutError(
                crate::error::TimeoutErrorType::String("command timeout exhausted".to_string()),
            )),
        }
    }
}

/// Quotes a possibly multi-part procedure name for interpolation into T-SQL.
///
/// Each decoded part is bracketed, so no separator, comment or statement
/// terminator can escape the identifier. The optional `;n` group is preserved.
fn quote_procedure_name(name: &str) -> TdsResult<String> {
    let mut chars = name.char_indices().peekable();
    let mut delimiter = None;
    let mut group_separator = None;
    while let Some((i, c)) = chars.next() {
        match (delimiter, c) {
            (None, '[') => delimiter = Some(']'),
            (None, '"') => delimiter = Some('"'),
            (None, ';') => {
                group_separator = Some(i);
                break;
            }
            (Some(close), c) if c == close => {
                if chars.peek().is_some_and(|&(_, next)| next == close) {
                    chars.next();
                } else {
                    delimiter = None;
                }
            }
            _ => {}
        }
    }
    let (body, group) = match group_separator.map(|i| (&name[..i], &name[i + 1..])) {
        Some((body, group)) if !group.is_empty() && group.bytes().all(|b| b.is_ascii_digit()) => {
            (body, Some(group))
        }
        Some(_) => {
            return Err(UsageError(format!("Invalid procedure name '{name}'")));
        }
        None => (name, None),
    };

    let parts = crate::sql_identifier::parse_multipart_identifier(body, true)?;
    if parts.iter().flatten().next().is_none_or(String::is_empty)
        || parts
            .last()
            .and_then(Option::as_ref)
            .is_none_or(String::is_empty)
    {
        return Err(UsageError(format!("Invalid procedure name '{name}'")));
    }
    let mut quoted = crate::sql_identifier::build_multipart_name(&parts);
    if let Some(group) = group {
        quoted.push(';');
        quoted.push_str(group);
    }
    Ok(quoted)
}

/// State of the `ReturnStatus` token observed while draining the most recent
/// cursor RPC response. Distinguishes "no token was sent" from an actual raw
/// status value, so neither case is silently collapsed at interpretation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::connection) enum ReturnStatus {
    /// No `ReturnStatus` token was sent for the most recent RPC.
    NotReceived,
    /// The server sent a `ReturnStatus` token carrying this raw value.
    Received(i32),
}

/// Memoized cell decryptor paired with the column metadata it was built for, so
/// it can be rebuilt when the result set changes.
type MemoizedCellDecryptor = (
    Arc<ColMetadataToken>,
    Option<Arc<dyn crate::security::cell_decryptor::CellDecryptor>>,
);

#[derive(Debug)]
enum ActiveRowReadState {
    /// No row is positioned: either nothing has been fetched yet or the result
    /// set is exhausted. `read_row_column` reports `RowEnded` here.
    Idle,
    /// A row is positioned and partially read; `next_column_index` columns have
    /// been consumed and more remain on the wire.
    RowPaused(Box<RowPauseState>),
    /// A row is positioned with an active PLP column stream mid-flight.
    PlpPaused(Box<PlpPauseState>),
}

/// One chunk of an active PLP (partially-length-prefixed) column stream,
/// returned by [`TdsClient::read_active_plp_chunk`].
///
/// Carries both facts a streaming consumer needs after each read: how many
/// bytes landed in the output buffer, and whether the stream is now finished.
/// Combining them avoids a second `&self` call and keeps the "reached end"
/// answer consistent with the read that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlpChunk {
    /// Number of bytes written into the caller's buffer by this read.
    pub read: usize,
    /// `true` once the PLP stream has been fully consumed; the caller should
    /// stop reading and resume the row cursor.
    pub reached_end: bool,
    /// Declared total length of the whole PLP value in wire bytes when the
    /// server sent a known-length PLP header; `None` for unknown-length
    /// (streamed) PLP whose total is not known in advance. Lets a consumer
    /// report the concrete bytes-remaining indicator instead of `SQL_NO_TOTAL`.
    pub known_total: Option<u64>,
    /// Cumulative wire bytes consumed from this PLP value across all chunks,
    /// including this read. With `known_total`, the bytes still available
    /// before this call are `known_total - (total_read - read)`.
    pub total_read: usize,
}

/// Outcome of [`TdsClient::read_row_column`], the ODBC pull-cursor column fetch.
#[derive(Debug, PartialEq)]
pub enum CursorColumn {
    /// A fully decoded, materialized column value (non-PLP).
    Value {
        /// The decoded value.
        value: ColumnValues,
        /// Base type declared by a `sql_variant` column, `None` otherwise. The
        /// decoded value cannot always recover it, since `varchar` and
        /// `nvarchar` both arrive as [`ColumnValues::String`].
        variant_base: Option<TdsDataType>,
    },
    /// `target` is a PLP column; its bytes are streamed via
    /// [`TdsClient::read_active_plp_chunk`] until
    /// [`PlpChunk::reached_end`] is `true`.
    PlpStreaming {
        /// Collation for the whole stream, fixed for its lifetime. `None` for
        /// binary PLP types, so callers do not need a separate lookup per chunk.
        collation: Option<SqlCollation>,
    },
    /// `target` was already read or skipped (forward-only violation). The
    /// cursor is left positioned on its next undecoded column.
    AlreadyConsumed,
    /// No row is positioned (cursor is idle / row already fully consumed).
    RowEnded,
}

/// Outcome of [`TdsClient::read_row_column_into`]: [`CursorColumn`] with the
/// value delivered to the caller's [`RowWriter`] instead of returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnRead {
    /// The value (or NULL) of `target` was written to the writer under its
    /// column index, preceded by [`RowWriter::write_variant_base_type`] for a
    /// `sql_variant` column.
    Written,
    /// `target` is a PLP column; nothing was written. Its bytes are streamed
    /// via [`TdsClient::read_active_plp_chunk`], as for
    /// [`CursorColumn::PlpStreaming`].
    PlpStreaming {
        /// Collation for the whole stream; `None` for binary PLP types.
        collation: Option<SqlCollation>,
    },
    /// As [`CursorColumn::AlreadyConsumed`].
    AlreadyConsumed,
    /// As [`CursorColumn::RowEnded`].
    RowEnded,
}

/// Result of a non-blocking pull-cursor attempt on concrete [`TdsClient`].
///
/// This polling surface is not part of [`ResultSet`]; synchronous bindings use
/// it directly and continue with the matching async client method on `Pending`.
#[derive(Debug, PartialEq)]
pub enum CursorPoll<T> {
    /// The operation completed entirely from bytes already buffered by the
    /// transport.
    Ready(T),
    /// The existing async cursor method must continue the operation.
    ///
    /// No transport bytes or cursor state were consumed by the attempt.
    Pending,
}

impl<T> CursorPoll<T> {
    /// Returns a buffered result immediately or invokes `fallback` once when
    /// asynchronous continuation is required.
    pub fn resolve<E>(self, fallback: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        match self {
            Self::Ready(value) => Ok(value),
            Self::Pending => fallback(),
        }
    }
}

/// Result of a concrete [`TdsClient`] attempt to decode the next row from
/// transport-buffered bytes.
///
/// `Pending` is non-destructive. `Partial` has written a prefix, so callers must
/// reuse the same writer with [`TdsClient::finish_row_into`].
#[derive(Debug, PartialEq)]
pub enum BufferedRowPoll {
    /// A complete row was written.
    Complete,
    /// A row prefix was written and the cursor holds the continuation state.
    Partial,
    /// No row bytes or cursor state were consumed.
    Pending,
    /// The current result set was already exhausted.
    Exhausted,
}

/// Where a connection stands in the RESETCONNECTION handshake (MS-TDS
/// 2.2.3.1.2). The bit is armed on the connection and consumed by the packet
/// writer, so confirming that the server honored it needs all three states
/// rather than a single "pending" flag: only [`AwaitingAck`](Self::AwaitingAck)
/// means an acknowledgement is genuinely owed and its absence is a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResetAckState {
    /// No reset armed or outstanding.
    Idle,
    /// Armed on the writer; no request has carried the bit to the server yet.
    /// Carries the mode so a request boundary can re-arm it: `PacketWriter::new`
    /// consumes the arm before any bytes are written, so a message abandoned
    /// mid-serialization takes the arm with it.
    Armed(ResetConnectionMode),
    /// A request carried the bit; its response must contain the
    /// `ResetConnection` ENVCHANGE.
    AwaitingAck,
}

/// Result of beginning or continuing a streamed PLP parameter write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamedParamStatus {
    /// The server still expects a streamed parameter value. Stream its chunks
    /// next via [`TdsClient::write_streamed_chunk`], or its rows via
    /// [`TdsClient::write_streamed_tvp_cells`] when `param_name` is a
    /// [`RpcParameter::data_at_exec_table`], then call
    /// [`TdsClient::end_streamed_param`] (or
    /// [`TdsClient::end_execute_prepared_param`] for a prepared stream).
    NeedData {
        /// Name of the streamed parameter now awaiting its value chunks.
        param_name: String,
    },
    /// All streamed parameters have been written, and the server response has
    /// been positioned exactly as after a normal execute call.
    Complete(StatementResult),
}

/// Result for one command in a prepared RPC batch.
#[derive(Debug, Clone)]
pub struct PreparedBatchRowResult {
    /// Caller-supplied row index, preserved across skipped application rows.
    pub row_index: usize,
    /// Aggregate update count reported for this RPC, or `None` when unavailable.
    pub rows_affected: Option<u64>,
    /// SQL Server errors associated with this RPC.
    pub errors: Vec<SqlErrorInfo>,
    /// Whether the RPC produced a row-returning result set.
    pub has_result_set: bool,
    /// Whether the RPC produced at least one informational message.
    pub has_info: bool,
}

/// Ordered results from one logical prepared RPC batch.
#[derive(Debug, Clone)]
pub struct PreparedBatchResult {
    /// One result for every RPC command serialized into the request.
    pub rows: Vec<PreparedBatchRowResult>,
    /// Whether the server returned a boundary for every serialized RPC.
    pub complete: bool,
}

#[derive(Debug)]
struct PreparedBatchReadState {
    remaining: std::vec::IntoIter<usize>,
    current: Option<PreparedBatchRowResult>,
    completed: Vec<PreparedBatchRowResult>,
    /// The set whose unread rows the last advance discarded, with its error
    /// count when the discard ended.
    discarded: Option<(usize, usize)>,
}

impl PreparedBatchReadState {
    fn next_row(row_index: usize) -> PreparedBatchRowResult {
        PreparedBatchRowResult {
            row_index,
            rows_affected: None,
            errors: Vec::new(),
            has_result_set: false,
            has_info: false,
        }
    }
}

impl PreparedBatchResult {
    /// Sum of reported update counts, or `None` when none were available.
    pub fn total_rows_affected(&self) -> Option<i64> {
        let mut counts = self.rows.iter().filter_map(|row| row.rows_affected);
        let first = counts.next()?;
        Some(
            counts.fold(i64::try_from(first).unwrap_or(i64::MAX), |total, count| {
                total.saturating_add(i64::try_from(count).unwrap_or(i64::MAX))
            }),
        )
    }
}

/// State machine for an in-progress incremental (streamed) PLP parameter write,
/// parked as owned state on the client between calls (mirrors the read side's
/// [`ActiveRowReadState`]). `Active` holds the suspended RPC message plus the
/// streamed parameters whose headers have not yet been emitted.
#[derive(Debug)]
enum StreamedWriteState {
    Idle,
    Active(Box<StreamedWriteContext>),
}

#[derive(Debug)]
enum StreamedXmlBomState {
    NotXml,
    Pending { prefix: [u8; 2], len: u8 },
    Written,
}

impl StreamedXmlBomState {
    fn for_param(param: &RpcParameter) -> Self {
        if matches!(param.streamed_sql_type(), Some(StreamedSqlType::Xml)) {
            Self::Pending {
                prefix: [0; 2],
                len: 0,
            }
        } else {
            Self::NotXml
        }
    }

    fn has_pending_bytes(&self) -> bool {
        matches!(self, Self::Pending { len, .. } if *len != 0)
    }
}

/// Owned context for a suspended, partially-written streamed RPC.
#[derive(Debug)]
struct StreamedWriteContext {
    /// The parked outgoing RPC message. The parameter currently open for data
    /// has had its header (status byte + `TYPE_INFO`) written; the PLP length
    /// field (the unknown-length opener, or `PLP_NULL`) and the value chunks are
    /// appended afterwards by the streaming driver.
    message: SuspendedMessage,
    /// Values after the open one, in caller order. Materialized ones are
    /// written when the streamed value before them closes, as msodbcsql's
    /// `AddRPCUserParameters` resumes at the next ordinal.
    pending: std::collections::VecDeque<RpcParameter>,
    /// Collation used to write `TYPE_INFO` for subsequent values.
    db_collation: SqlCollation,
    /// Whether the remaining values are sent with their names.
    value_binding: ValueBinding,
    /// `true` once the unknown-length PLP opener (`PLP_UNKNOWN_LEN`) has been
    /// written for the currently-open parameter — i.e. at least one value chunk
    /// has been emitted. The opener is written lazily (on the first chunk) so a
    /// parameter can still resolve to NULL before any data is sent.
    value_opened: bool,
    /// XML values require exactly one UTF-16LE BOM. The first two caller bytes
    /// are held until a caller-supplied BOM can be recognized across chunks.
    xml_bom_state: StreamedXmlBomState,
    /// `true` when the caller has signalled the currently-open parameter is NULL
    /// via [`TdsClient::write_streamed_null`]. Closing the parameter then writes
    /// `PLP_NULL` instead of an opener + terminator, and no chunks may follow.
    null_signaled: bool,
    /// Configured timeout reused for each resumed streaming operation.
    timeout_sec: Option<u32>,
    prepared: Option<StreamedPreparedContext>,
    /// Row position when the open parameter is a table-valued parameter. The
    /// PLP fields above then describe its open cell, if any.
    table: Option<Box<streamed_tvp::StreamedTableCursor>>,
    /// The parked request's transaction stamp, held until its end-of-message is
    /// sent or it is withdrawn (`TdsClient::stamp_mars_transaction`).
    txn_guard: Option<OwnedRwLockReadGuard<()>>,
    /// The RPC is paused before a data-at-execution value that the ODBC layer
    /// must convert from its collected chunks before serialization.
    awaiting_deferred: bool,
}

#[derive(Debug)]
struct StreamedPreparedContext {
    issued_id: Option<StatementId>,
    /// Parameter names of the issued plan's declaration, in order.
    declaration: Box<[String]>,
    orphaned: Option<StatementId>,
}

/// A streamed RPC's values in caller order, split at the first
/// data-at-execution one.
#[derive(Debug)]
struct StreamedParams {
    /// The RPC prefix.
    leading: Vec<RpcParameter>,
    /// The first data-at-execution value and everything after it.
    trailing: std::collections::VecDeque<RpcParameter>,
}

impl StreamedParams {
    fn in_order(&self) -> impl Iterator<Item = &RpcParameter> {
        self.leading.iter().chain(&self.trailing)
    }

    /// The `@params` declaration.
    fn declaration(&self) -> TdsResult<String> {
        let mut declaration = String::new();
        build_parameter_list_string(self.in_order(), &mut declaration)?;
        Ok(declaration)
    }
}

/// Cached row-buffering eligibility paired with the exact metadata allocation it describes.
#[derive(Debug)]
struct BufferedRowSupport {
    /// Metadata allocation whose eligibility was evaluated.
    metadata: Arc<ColMetadataToken>,
    /// Whether all columns support buffered whole-row decoding.
    whole_row: bool,
    /// Number of inline columns before the first PLP, when a safe prefix exists.
    prefix_len: Option<usize>,
}

/// A result set's classification and the metadata allocation it was read with.
#[derive(Debug)]
struct ResultSetClassification {
    metadata: Arc<ColMetadataToken>,
    classification: DataClassificationMetadata,
}

/// A result set's metadata and classification, which a `TdsRequest` keeps once
/// it hands its session back at the end of its response, as a client keeps them
/// after its own response ends.
#[derive(Debug)]
pub(crate) struct ResultSetDescription {
    metadata: Arc<ColMetadataToken>,
    classification: Option<Box<ResultSetClassification>>,
}

impl ResultSetDescription {
    pub(crate) fn columns(&self) -> &Vec<ColumnMetadata> {
        &self.metadata.columns
    }

    pub(crate) fn data_classification(&self) -> Option<&DataClassificationMetadata> {
        let entry = self.classification.as_deref()?;
        Arc::ptr_eq(&self.metadata, &entry.metadata).then_some(&entry.classification)
    }

    pub(crate) fn clear_classification(&mut self) {
        self.classification = None;
    }
}

/// Per-client MARS bookkeeping, boxed inside [`TdsClient`] so non-MARS clients
/// pay zero heap or inline-state overhead.
#[derive(Debug)]
struct MarsClientState {
    is_child_session: bool,
    primary_token: Option<ActiveRequestToken>,
    primary_reset_guard: Option<ResetCarrierGuard>,
    reset_acked: bool,
    /// The reset this session carried was withdrawn with its message, for the
    /// holder of the carrier guard to re-arm on the connection.
    reset_withdrawn: bool,
    /// A batch on this session began, ended, or enlisted a transaction itself.
    txn_envchange_applied: bool,
    /// An operation on this client started and has not returned: a `TdsRequest`
    /// operation on its session client, or the outermost public call on a client
    /// a caller drives itself (see [`PrimaryCall`]). Still set once its future is
    /// dropped, when the parser and send state the future held are gone.
    operation_in_flight: bool,
    /// A call on the primary was dropped mid-operation and its session settled
    /// unread; the next call that continues a response reports it, once.
    call_interrupted: bool,
    /// The connection-default environment fields the current batch changed.
    batch_env: EnvFields,
    /// When the request this session client serves was admitted, relative to the
    /// connection's other requests.
    request_interval: Option<RequestInterval>,
    in_tm_request: bool,
    /// Set by `TdsRequest` command wrappers (`execute`, `execute_sp_executesql`,
    /// `execute_stored_procedure`, `execute_prepared`, `unprepare`,
    /// `begin_sp_executesql`) whose `prepare_for_command` already ran admission
    /// and any eligible environment resync for that call, so the immediate
    /// inner `check_connection` does not fire a second `ENV_RESYNC_QUERY`.
    /// Cleared unconditionally in `RequestCall::drop` and `reset_for_reuse`.
    in_request_command: bool,
    /// `SharedEnvState::database_change_count` at which checkout's own
    /// `ENV_RESYNC_QUERY` ran and discarded a stale answer, so the immediate
    /// first command on `acquire_session_mut` or `MarsSessionLease` skips a
    /// duplicate probe unless another environment change happens first.
    /// Consumed once by `mars_child_should_resync`.
    skip_resync_at_env_version: Option<u64>,
    /// Set while the primary's command holds its session across the end of a
    /// response it read before sending its own request (see
    /// [`PrimarySessionHold`]); `None` on session clients.
    session_hold: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Set while this client's bulk copy holds the connection's internal
    /// transaction claim (`MarsConnection::claim_internal_transaction`).
    internal_txn_owner: std::sync::Weak<()>,
    /// Time this session client's command already spent being admitted, charged
    /// to the command's budget by the next `check_connection`.
    admission_elapsed: Duration,
    /// `SharedEnvState::database_change_count` last synced into `negotiated_settings`,
    /// cleared whenever a batch mutates local env fields so stale values are re-synced.
    synced_env_version: Option<u64>,
    /// Bookkeeping for a [`MarsSessionLease`] owning this child client, stored
    /// here so `MarsSessionLease` stays pointer-sized without double-boxing.
    lease_token: Option<ActiveRequestToken>,
    lease_reset_guard: Option<ResetCarrierGuard>,
    lease_checkout_generation: u64,
}

impl MarsClientState {
    fn new_primary() -> Self {
        Self {
            is_child_session: false,
            primary_token: None,
            primary_reset_guard: None,
            reset_acked: false,
            reset_withdrawn: false,
            txn_envchange_applied: false,
            operation_in_flight: false,
            call_interrupted: false,
            batch_env: EnvFields::default(),
            request_interval: None,
            in_tm_request: false,
            in_request_command: false,
            skip_resync_at_env_version: None,
            session_hold: Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
            internal_txn_owner: std::sync::Weak::new(),
            admission_elapsed: Duration::ZERO,
            synced_env_version: None,
            lease_token: None,
            lease_reset_guard: None,
            lease_checkout_generation: 0,
        }
    }

    fn new_child() -> Self {
        Self {
            is_child_session: true,
            primary_token: None,
            primary_reset_guard: None,
            reset_acked: false,
            reset_withdrawn: false,
            txn_envchange_applied: false,
            operation_in_flight: false,
            call_interrupted: false,
            batch_env: EnvFields::default(),
            request_interval: None,
            in_tm_request: false,
            in_request_command: false,
            skip_resync_at_env_version: None,
            session_hold: None,
            internal_txn_owner: std::sync::Weak::new(),
            admission_elapsed: Duration::ZERO,
            synced_env_version: None,
            lease_token: None,
            lease_reset_guard: None,
            lease_checkout_generation: 0,
        }
    }

    fn reset_for_reuse(&mut self) {
        debug_assert!(self.is_child_session);
        *self = Self {
            synced_env_version: self.synced_env_version,
            ..Self::new_child()
        };
    }

    /// Resets per-command MARS bookkeeping at a new command boundary on a
    /// primary client or retained session lease. Destructures `Self` so any new
    /// field must be classified here as per-command vs. across-commands.
    fn reset_for_command(&mut self) {
        let Self {
            txn_envchange_applied,
            // Lifetime, admission, carrier, and lease-scoped fields preserved
            // across commands on the same primary client or retained lease:
            is_child_session: _,
            primary_token: _,
            primary_reset_guard: _,
            reset_acked: _,
            reset_withdrawn: _,
            operation_in_flight: _,
            call_interrupted: _,
            batch_env: _, // Settled explicitly by commit/abort_mars_batch_env_if_dirty.
            request_interval: _,
            in_tm_request: _,
            in_request_command: _, // Cleared unconditionally by RequestCall::drop.
            skip_resync_at_env_version: _, // Consumed right after reset_mars_command_state in check_connection.
            session_hold: _,
            internal_txn_owner: _,
            admission_elapsed: _,
            synced_env_version: _,
            lease_token: _,
            lease_reset_guard: _,
            lease_checkout_generation: _,
        } = self;
        *txn_envchange_applied = false;
    }
}

/// How [`TdsClient::release_mars_primary_session`] treats a session its command
/// still uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimaryRelease {
    /// Keeps it while its result set or streamed write is open, or while the
    /// command holds it.
    IfClean,
    /// A call dropped mid-operation: what it was reading or sending is settled
    /// unread.
    Interrupted,
    /// The client is being dropped.
    ClientDropped,
}

/// Keeps a MARS primary's session and admission across the end of a response
/// its command reads before sending its own request. The command's future owns
/// it, so a command dropped meanwhile ends the hold with it.
struct PrimarySessionHold(Arc<std::sync::atomic::AtomicBool>);

impl PrimarySessionHold {
    fn new(flag: &Arc<std::sync::atomic::AtomicBool>) -> Self {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        Self(Arc::clone(flag))
    }
}

impl Drop for PrimarySessionHold {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// One public call on a client, which gives a MARS primary's session back when
/// the call returns, however it returns: with its result, through an error from
/// any exit, or by its future being dropped.
///
/// Every public method that can admit the primary or read its response runs its
/// body through one, as `let mut call = self.primary_call()?;`, then
/// `call.<method>_impl(..)` and `call.complete(result)` (`primary_read` for a
/// call that continues a response), so a response that ends on an error exit is
/// given back where the call returns, as on its success path, rather than at the
/// primary's next command (see [`TdsClient::release_mars_primary_session_if_clean`]).
///
/// The outermost call on a MARS client marks the client's operation in flight
/// until it completes. A call dropped first took its parser and send state with
/// it, even with a result set open: the primary's session is then settled at
/// once, as a dropped command's is, and the next read reports the interruption.
/// On a session client the mark stays, for the request holding the client to
/// settle at its next call. Without MARS it costs a few branches; on a primary
/// mid-response, a few field checks and two relaxed loads. It takes no lock and
/// adds no await.
pub(in crate::connection) struct PrimaryCall<'a> {
    client: &'a mut TdsClient,
    /// This call set the client's in-flight mark, so its drop or completion
    /// clears it: the outermost call on a MARS client outside a request's own
    /// operation.
    tracked: bool,
}

impl PrimaryCall<'_> {
    /// The call returned `result`, so it is no longer in flight.
    pub(in crate::connection) fn complete<T>(self, result: T) -> T {
        if self.tracked {
            self.client.end_mars_operation();
        }
        result
    }
}

impl std::ops::Deref for PrimaryCall<'_> {
    type Target = TdsClient;

    fn deref(&self) -> &TdsClient {
        self.client
    }
}

impl std::ops::DerefMut for PrimaryCall<'_> {
    fn deref_mut(&mut self) -> &mut TdsClient {
        self.client
    }
}

impl Drop for PrimaryCall<'_> {
    fn drop(&mut self) {
        // While unwinding the client's state may be mid-change; the client's own
        // drop settles the session then.
        if self.tracked && self.client.mars_operation_interrupted() {
            if !std::thread::panicking() {
                self.client.settle_interrupted_call();
            }
        } else if self.client.mars_primary_admitted() && !std::thread::panicking() {
            self.client.release_mars_primary_session_if_clean();
        }
    }
}

/// Active TDS connection to a SQL Server instance.
///
/// Created by [`TdsConnectionProvider::create_client()`](crate::connection_provider::tds_connection_provider::TdsConnectionProvider::create_client).
/// Provides methods for executing queries, managing transactions, and bulk copy.
#[derive(Debug)]
pub struct TdsClient {
    pub(crate) transport: AnyTransport,
    pub(crate) negotiated_settings: NegotiatedSettings,
    pub(crate) execution_context: ExecutionContext,
    pub(crate) recovery_context: Box<RecoveryContext>,
    mars: Option<Arc<MarsConnection>>,
    mars_state: Option<Box<MarsClientState>>,
    /// Where this connection stands in the RESETCONNECTION handshake. Driven by
    /// [`prepare_reset_connection`](TdsClient::prepare_reset_connection),
    /// [`observe_response_token`](TdsClient::observe_response_token), and
    /// [`on_reset_connection_ack`](TdsClient::on_reset_connection_ack).
    reset_state: ResetAckState,

    // pub(crate) batch_result: Option<BatchResult<'static>>,
    pub(crate) current_metadata: Option<Arc<ColMetadataToken>>,
    /// DATACLASSIFICATION read with a result set's COLMETADATA, paired with
    /// that metadata. It is surfaced only while that metadata is
    /// `current_metadata`, so it cannot outlive or move to another result set.
    /// Boxed to keep the client small.
    current_data_classification: Option<Box<ResultSetClassification>>,
    /// Memoized cell decryptor for `current_metadata`'s CEK table, paired with
    /// the metadata it was built for so it is rebuilt when the result set
    /// changes. `None` until the first encrypted result set is seen.
    current_decryptor: Option<MemoizedCellDecryptor>,
    buffered_row_support: Option<Box<BufferedRowSupport>>,
    count_map: HashMap<CurrentCommand, u64>,
    /// See [`requests_admitted`](Self::requests_admitted).
    requests_admitted: u64,
    /// See [`last_transaction_request_began`](Self::last_transaction_request_began).
    last_transaction_request_began: bool,
    /// Rows affected by the most recent statement; see [`last_rows_affected`](Self::last_rows_affected).
    last_rows_affected: i64,
    /// Per-statement affected-row counts captured (in order) from every counted
    /// DONE token seen since the last COLMETADATA or command start, excluding
    /// `SQLSELECT`-tagged counts (see
    /// [`last_rows_affected`](Self::last_rows_affected)). For a pure-DML batch
    /// (`UPDATE; DELETE; INSERT`) this holds one entry per statement so the ODBC
    /// layer can surface each as its own result set via
    /// [`take_dml_result_counts`](Self::take_dml_result_counts).
    dml_result_counts: Vec<i64>,
    prepared_batch: Option<Box<PreparedBatchReadState>>,
    /// How a statement error is reported for the language batch in flight. Set
    /// from [`ExecuteOptions::on_error`] by [`execute`](Self::execute) and put
    /// back to [`BatchErrorMode::Abort`] at every request boundary, so it cannot
    /// outlive the command that asked for it.
    batch_error_mode: BatchErrorMode,
    /// A statement error was returned under [`BatchErrorMode::Continue`] and the
    /// DONE tokens completing that statement have not all been read. They carry
    /// the error flag, which is otherwise a protocol violation.
    statement_error_completion_pending: bool,
    /// The next DONE completes a statement whose error was already returned
    /// under [`BatchErrorMode::Continue`] between results, so it must not be
    /// surfaced again as a result of its own.
    failed_statement_done_pending: bool,
    /// Errors of a statement that failed inside a row set under
    /// [`BatchErrorMode::Continue`], held until the DONE ending the row set so
    /// they are returned together.
    row_set_errors: Vec<SqlErrorInfo>,
    /// Tokens read since the first entry in `row_set_errors`; bounds that run.
    row_set_error_tokens: u32,
    /// Text bytes held in `row_set_errors`; see
    /// [`MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT`].
    row_set_error_bytes: usize,
    /// DONE count of the row set just completed; see
    /// [`last_result_row_count`](Self::last_result_row_count).
    last_result_row_count: Option<u64>,

    pub(in crate::connection) return_values: Vec<ReturnValue>,
    info_messages: Vec<SqlInfoMessage>,
    next_diagnostic_ordinal: u64,
    /// Whether the work most recently completed on this connection substituted
    /// a character the narrow encoding it was sent in could not represent.
    ///
    /// Usually one message: captured from it once it is built, or noted
    /// directly by a caller that converts a data-at-execution chunk itself.
    /// A bulk copy is the exception — `BulkCopy::write_to_server_zerocopy`
    /// spans several messages and restores the aggregate across every batch
    /// here, so this is not always "the last message" and must not be
    /// documented as such. Drained by
    /// [`take_code_page_conversion_loss`](Self::take_code_page_conversion_loss).
    code_page_conversion_loss: bool,
    /// Per-statement Always Encrypted parameter metadata, keyed by the same
    /// client-issued [`StatementId`] as `prepared_handles`. Captured by
    /// `execute_sp_prepare` / `sp_prepexec` from
    /// `sp_describe_parameter_encryption` and reused by `execute_sp_execute` to
    /// encrypt parameter values without describing again. Holds an `Arc` to the
    /// same describe result stored in `query_metadata_cache`, pinning it for the
    /// statement's lifetime even if the shared cache evicts it. Evicted when the
    /// statement is unprepared or superseded, and cleared on reconnect.
    prepared_param_encryption: HashMap<
        StatementId,
        std::sync::Arc<
            crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult,
        >,
    >,
    /// Connection-scoped cache of `sp_describe_parameter_encryption` results,
    /// keyed by (database, query text), so every parameterized execution of the
    /// same statement reuses the describe result instead of re-querying the
    /// server. Mirrors the SqlClient/JDBC query-metadata caches.
    query_metadata_cache: crate::security::query_metadata_cache::QueryMetadataCache,
    /// Number of `sp_describe_parameter_encryption` round-trips actually sent to
    /// the server (query-metadata cache misses). Exposed for observability and to
    /// let tests confirm the cache elides repeat describes.
    describe_round_trips: u64,
    /// Plaintext column encryption keys retained from the current command's
    /// `sp_describe_parameter_encryption` call, keyed by normalized parameter
    /// name (leading `@` stripped, ASCII-uppercased). An encrypted RETURNVALUE
    /// output parameter carries no CEK table and reuses the CEK that encrypted
    /// the matching input parameter, so these are consulted when decrypting
    /// output parameters. Cleared and repopulated by `encrypt_parameters` on
    /// every command.
    output_param_ceks: HashMap<String, Arc<zeroize::Zeroizing<Vec<u8>>>>,
    /// RPC ordinal and declared name of each output value the current command
    /// bound by ordinal. SQL Server returns such a value with an empty name;
    /// the name is restored so callers, and the CEK lookup above, see what a
    /// named send returns. msodbcsql pairs them by ordinal (`GetReturnValue`).
    output_names_by_ordinal: Vec<(u16, String)>,
    /// State of the most recent `ReturnStatus` token, captured while draining a
    /// cursor RPC response and interpreted as a [`CursorStatus`](crate::cursor::CursorStatus).
    pub(in crate::connection) last_return_status: ReturnStatus,
    pub(in crate::connection) current_result_set_has_been_read_till_end: bool,
    /// Whether the DONE that exhausted the current row set was `DONEINPROC`.
    /// Only that token makes MORE ambiguous between another application result
    /// and the RPC's protocol-only completion tail.
    current_result_ended_with_done_in_proc: bool,

    /// Column Encryption setting for the command currently executing. Set by
    /// each execute entry point; consulted by the parameter-encryption and
    /// result-decryption paths to honor per-command overrides.
    current_command_ce_setting: crate::connection::client_context::ExecutionColumnEncryptionSetting,

    /// The [`StatementId`] awaiting its `@handle` from an in-flight managed
    /// `sp_prepexec` (armed by [`execute_prepared`](Self::execute_prepared));
    /// `None` once captured, aborted, or on the raw protocol path (sp_* RPCs directly,
    /// where `@handle` is left in `return_values` like any other output parameter).
    pending_capture: Option<StatementId>,
    /// Always Encrypted metadata produced for the in-flight `sp_prepexec`,
    /// pinned under the statement's id when its handle is captured from the
    /// token stream.
    pending_prepared_param_encryption: Option<
        Arc<crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult>,
    >,

    /// Monotonic source of [`StatementId`]s for managed prepared statements.
    /// Never reset (including across reconnect) so an id is never reused within
    /// this client's lifetime.
    next_statement_id: u64,
    /// Live server handles of prepared statements, keyed by their client-issued
    /// [`StatementId`]. Owned by the sp_* RPCs: written by `execute_sp_prepare`
    /// and by `push_return_value` when the `sp_prepexec` `@handle` RETURNVALUE
    /// lands, removed by `execute_sp_unprepare`. Cleared on reconnect — the old
    /// session's handles are gone — so "stale" collapses to "absent from the
    /// map".
    prepared_handles: HashMap<StatementId, i32>,

    /// The remaining request timeout for operations. This is updated after each token read.
    pub(in crate::connection) remaining_request_timeout: Option<Duration>,

    /// The cancel handle for this client. Used to cancel operations.
    pub(in crate::connection) cancel_handle: Option<CancelHandle>,

    /// One-shot evidence that the latest interrupted read reached DONE_ATTN and
    /// applied its drained control tokens while the transport remained live.
    interrupted_read_settled: bool,

    /// Set while [`abandon_query`](Self::abandon_query) discards a response:
    /// discarded output parameters are not decrypted, as on the ATTENTION path.
    discarding_response: bool,

    /// Empty metadata vector for returning when no metadata is available
    empty_metadata: Vec<ColumnMetadata>,

    // Active PLP stream state when row decoding paused at a PLP target column.
    active_row_read_state: ActiveRowReadState,

    /// The box of the last row the cursor finished, kept for the next row it
    /// parks: a row-wise fetch parks every row, and a fresh box per row costs
    /// an allocation and a free each time.
    spare_row_pause: Option<Box<RowPauseState>>,

    /// The same for a row paused at a PLP column, whose state is boxed apart
    /// from the row's.
    spare_plp_pause: Option<Box<PlpPauseState>>,

    /// Set by [`peek_past_current_row`](Self::peek_past_current_row) when it
    /// finds another row: that row is fully positioned (its header has been
    /// read) but not yet exposed to a caller, so the *next*
    /// [`next_row_cursor`](Self::next_row_cursor) call must return it
    /// directly instead of draining it as an abandoned row and reading past
    /// it. Consumed (reset to `false`) the moment that next call runs, and
    /// invalidated by anything that discards `active_row_read_state` first
    /// (see `drain_active_row_if_needed`).
    row_already_positioned: bool,

    /// A token read by the RPC-terminator look-ahead
    /// (see [`settle_rpc_terminator`](Self::settle_rpc_terminator)) that turned
    /// out to start another result instead of ending the response. Replayed by
    /// [`next_response_token`](Self::next_response_token) before the wire is
    /// touched again. Boxed to keep the client — and every future that owns it
    /// by value — small.
    parked_token: Option<Box<Tokens>>,

    /// Test-only: when `Some`, [`check_and_reconnect`](Self::check_and_reconnect)
    /// reports this as the elapsed recovery time and skips the transport, so
    /// budget-exhaustion paths are exercised without live reconnect timing.
    #[cfg(test)]
    reconnect_elapsed_for_test: Option<Duration>,

    // Active incremental (streamed) PLP parameter-write state, if a streamed
    // RPC is mid-flight. Idle for the normal atomic send path.
    streamed_write_state: StreamedWriteState,

    // Last field: its Drop records retirement after the transport and client state.
    #[cfg(feature = "test-util")]
    pub(crate) reset_ack_filter: Option<Box<crate::test_client_support::ResetAckFilter>>,
}

/// Runs `fut` bounded by `remaining`, converting an elapsed timeout into
/// `Error::TimeoutError`. Extracted out of [`reconnect_with_policy`] so the
/// elapsed branch can be driven directly in a test (`tokio::time::pause` plus
/// a future that never resolves) instead of needing a live, slow connect
/// attempt to provoke it.
async fn attempt_within<T>(
    remaining: Duration,
    fut: impl Future<Output = TdsResult<T>>,
) -> TdsResult<T> {
    tokio::time::timeout(remaining, fut)
        .await
        .unwrap_or_else(|_elapsed| {
            Err(crate::error::Error::TimeoutError(
                crate::error::TimeoutErrorType::String(
                    "Reconnection attempt timed out".to_string(),
                ),
            ))
        })
}

/// Logs in again with `snapshot` replayed, under the one retry policy shared by
/// plain and MARS session recovery.
///
/// The whole recovery is bounded by `timeout`. Each attempt (DNS resolution
/// through login) is wrapped in whatever remains of that budget, and
/// `connect_timeout` is capped to the same remaining budget so it can't ask for
/// more than is left. Up to `connect_retry_count` attempts are made, with a
/// cancellable `connect_retry_interval` sleep between them that is skipped,
/// ending the recovery, when it would not fit. Cancellation and errors other
/// than transient connect errors end the recovery at once; running out of
/// attempts or time is [`SessionRecoveryFailed`](crate::error::Error::SessionRecoveryFailed).
pub(crate) async fn reconnect_with_policy(
    client_context: &ClientContext,
    snapshot: &SessionRecoveryData,
    timeout: Duration,
    cancel_handle: Option<&CancelHandle>,
) -> TdsResult<ConnectionParts> {
    use crate::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use crate::error::Error;

    let deadline = Instant::now() + timeout;
    let connect_retry_count = client_context.connect_retry_count;
    let connect_retry_interval = Duration::from_secs(client_context.connect_retry_interval as u64);
    let transport_context = &client_context.transport_context;

    let mut last_error: Option<Error> = None;
    let mut attempts = 0;

    for attempt in 0..connect_retry_count {
        // Wait before retry (not before first attempt)
        if attempt > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining < connect_retry_interval {
                info!(
                    attempt,
                    "Not enough time for retry interval, aborting reconnection"
                );
                break;
            }
            // Cancellable sleep — if the caller cancels, abort immediately
            // rather than blocking until the interval expires (matches ODBC's
            // recoveryCancelledEvent.Wait() interruptible sleep).
            CancelHandle::run_until_cancelled(cancel_handle, async {
                tokio::time::sleep(connect_retry_interval).await;
                Ok(())
            })
            .await?;
        }

        // Check deadline
        if Instant::now() >= deadline {
            info!("Reconnection deadline exceeded");
            break;
        }

        // Inject recovery data into the client context clone
        let mut reconnect_ctx = client_context.clone();

        // Cap the per-attempt connect timeout to the remaining reconnect budget.
        // `.max(1)`: `remaining` can be under a second this close to the deadline,
        // and `as_secs()` truncates that to 0 — which `create_base_stream_sequential`
        // has no "0 means default" fallback for, so it would time out the attempt
        // on its first poll instead of giving it a real chance. The outer
        // `attempt_within(remaining, ...)` below is the actual deadline backstop,
        // so rounding up here can't make an attempt outlive the reconnect budget.
        let remaining = deadline.saturating_duration_since(Instant::now());
        reconnect_ctx.connect_timeout = reconnect_ctx
            .connect_timeout
            .min(remaining.as_secs().max(1) as u32);

        info!(attempt, "Attempting reconnection");
        attempts += 1;
        // `connect_timeout` above only bounds the TCP-connect step inside
        // `connect_with_transport_context`; DNS resolution ahead of it is
        // otherwise unbounded here. Wrap the whole attempt (DNS through
        // login) in `remaining` too, so a slow resolver can't make a
        // single reconnect attempt outlive the overall reconnect deadline.
        let connect_result = CancelHandle::run_until_cancelled(
            cancel_handle,
            attempt_within(
                remaining,
                TdsConnectionProvider::connect_with_transport_context(
                    &reconnect_ctx,
                    transport_context,
                    Some(Box::new(snapshot.clone())),
                    None,
                ),
            ),
        )
        .await;
        match connect_result {
            Ok(parts) => return Ok(parts),
            Err(error @ (Error::OperationCancelledError(_) | Error::TokenAcquisitionCancelled)) => {
                info!(attempt, "Reconnection cancelled");
                return Err(error);
            }
            Err(e) => {
                if !e.is_transient_connect_error() {
                    return Err(e);
                }
                info!(attempt, "Reconnection attempt failed");
                last_error = Some(e);
            }
        }
    }

    // All attempts exhausted
    let message = last_error
        .map(|e| e.to_string())
        .unwrap_or_else(|| "Deadline exceeded".to_string());
    Err(Error::SessionRecoveryFailed { attempts, message })
}

impl Drop for TdsClient {
    fn drop(&mut self) {
        let Some(mars) = self.mars.clone() else {
            return;
        };
        let Some(state) = self.mars_state.as_mut() else {
            return;
        };
        if state.is_child_session {
            mars.recycle_session_settings(self.negotiated_settings.take());
            return;
        }
        // A command still running when its client goes away is settled like a
        // dropped request's.
        self.release_mars_primary_session(PrimaryRelease::ClientDropped);
        if let Some(state) = self.mars_state.as_mut()
            && let Some(mut guard) = state.primary_reset_guard.take()
            && state.reset_acked
        {
            guard.mark_acknowledged();
        }
    }
}

impl TdsClient {
    pub(crate) fn new(
        transport: AnyTransport,
        negotiated_settings: NegotiatedSettings,
        execution_context: ExecutionContext,
        client_context: ClientContext,
        login_session_state_tokens: Vec<SessionStateToken>,
    ) -> Self {
        if let Some(trace) = &client_context.connection_trace {
            trace.establish(negotiated_settings.client_connection_id);
        }
        let mut recovery_context = RecoveryContext::new();
        recovery_context.initialize(
            client_context,
            &negotiated_settings,
            &login_session_state_tokens,
        );
        Self::from_parts(
            transport,
            negotiated_settings,
            execution_context,
            recovery_context,
        )
    }

    /// Constructs an internal per-SMP-session [`TdsClient`] owned by a
    /// [`TdsRequest`] or internal MARS helper (resync / shared transaction).
    pub(crate) fn new_mars_session(
        transport: AnyTransport,
        negotiated_settings: NegotiatedSettings,
        execution_context: ExecutionContext,
        mars: Arc<MarsConnection>,
    ) -> Self {
        let mut client = Self::from_parts(
            transport,
            negotiated_settings,
            execution_context,
            RecoveryContext::new(),
        );
        client.mars = Some(mars);
        client.mars_state = Some(Box::new(MarsClientState::new_child()));
        client
    }

    #[cfg(test)]
    pub(crate) fn new_mars_primary_for_test(
        transport: AnyTransport,
        negotiated_settings: NegotiatedSettings,
        mars: Arc<MarsConnection>,
    ) -> Self {
        let mut client = Self::from_parts(
            transport,
            negotiated_settings,
            ExecutionContext::new(),
            RecoveryContext::new(),
        );
        client.mars = Some(mars);
        client.mars_state = Some(Box::new(MarsClientState::new_primary()));
        client
    }

    /// A plain client with no command started.
    fn from_parts(
        transport: AnyTransport,
        negotiated_settings: NegotiatedSettings,
        execution_context: ExecutionContext,
        recovery_context: RecoveryContext,
    ) -> Self {
        Self {
            transport,
            negotiated_settings,
            execution_context,
            recovery_context: Box::new(recovery_context),
            mars: None,
            mars_state: None,
            reset_state: ResetAckState::Idle,
            current_metadata: None,
            current_data_classification: None,
            current_decryptor: None,
            buffered_row_support: None,
            count_map: HashMap::new(),
            requests_admitted: 0,
            last_transaction_request_began: false,
            last_rows_affected: -1,
            dml_result_counts: Vec::new(),
            prepared_batch: None,
            batch_error_mode: BatchErrorMode::Abort,
            statement_error_completion_pending: false,
            failed_statement_done_pending: false,
            row_set_errors: Vec::new(),
            row_set_error_tokens: 0,
            row_set_error_bytes: 0,
            last_result_row_count: None,
            return_values: Vec::new(),
            info_messages: Vec::new(),
            next_diagnostic_ordinal: 0,
            code_page_conversion_loss: false,
            prepared_param_encryption: HashMap::new(),
            query_metadata_cache: crate::security::query_metadata_cache::QueryMetadataCache::new(),
            describe_round_trips: 0,
            output_param_ceks: HashMap::new(),
            output_names_by_ordinal: Vec::new(),
            last_return_status: ReturnStatus::NotReceived,
            current_result_set_has_been_read_till_end: false,
            current_result_ended_with_done_in_proc: false,
            current_command_ce_setting:
                crate::connection::client_context::ExecutionColumnEncryptionSetting::default(),
            pending_capture: None,
            pending_prepared_param_encryption: None,
            next_statement_id: 0,
            prepared_handles: HashMap::new(),
            remaining_request_timeout: None,
            cancel_handle: None,
            interrupted_read_settled: false,
            discarding_response: false,
            empty_metadata: Vec::new(),
            active_row_read_state: ActiveRowReadState::Idle,
            spare_row_pause: None,
            spare_plp_pause: None,
            row_already_positioned: false,
            parked_token: None,
            #[cfg(test)]
            reconnect_elapsed_for_test: None,
            streamed_write_state: StreamedWriteState::Idle,
            #[cfg(feature = "test-util")]
            reset_ack_filter: None,
        }
    }

    /// Transitions a freshly logged-in [`TdsClient`] into `[MC-SMP]` MARS mode
    /// (`MS-TDS 2.2.6.4` / `MC-SMP 3.1`).
    ///
    /// Called by `TdsConnectionProvider::logged_in` immediately after `LOGIN7`
    /// completes when MARS was negotiated with SQL Server 2005+ (TDS 7.2+).
    pub(crate) fn activate_mars(&mut self) -> TdsResult<()> {
        if self.mars.is_some() {
            return Ok(());
        }
        let (template, raw_stream) = {
            let net = self.transport.as_network_mut().ok_or_else(|| {
                crate::error::Error::ImplementationError(
                    "MARS requires a NetworkTransport".to_string(),
                )
            })?;
            let template = net.smp_transport_template();
            let raw_stream = net.take_raw_stream()?;
            (template, raw_stream)
        };
        let multiplexer = SmpMultiplexer::start(
            raw_stream,
            crate::connection::mars::mars_recv_window(
                template.packet_size,
                self.negotiated_settings.login_ack_server_version,
            ),
        );
        let recovery_context =
            std::mem::replace(&mut *self.recovery_context, RecoveryContext::new());
        let mars = MarsConnection::new(
            multiplexer,
            template.clone(),
            &self.negotiated_settings,
            recovery_context,
        );
        self.transport =
            AnyTransport::network(NetworkTransport::from_smp_template_parked(&template));
        self.mars = Some(mars);
        self.mars_state = Some(Box::new(MarsClientState::new_primary()));
        Ok(())
    }

    /// Returns `true` when MARS (`[MC-SMP]`) was negotiated and activated on this connection.
    #[inline]
    pub fn is_mars_enabled(&self) -> bool {
        self.mars.is_some()
    }

    /// Returns a cloneable [`MarsHandle`] for low-level drivers (such as ODBC)
    /// that acquire [`MarsSessionLease`] instances outside a parent mutex.
    pub fn mars_handle(&self) -> Option<MarsHandle> {
        self.mars.as_ref().map(|m| MarsHandle::new(Arc::clone(m)))
    }

    /// Creates a new concurrent [`TdsRequest`] handle bound to this MARS connection.
    ///
    /// Multiple [`TdsRequest`] handles can execute queries, iterate rows, stream
    /// DAE parameters, or run bulk copy concurrently over shared `&TdsClient`.
    ///
    /// # Errors
    /// Returns [`UsageError`] if MARS is not enabled on this connection, or
    /// [`Error::ConnectionClosed`](crate::error::Error::ConnectionClosed) if the
    /// physical MARS connection is closed or broken.
    pub fn create_request(&self) -> TdsResult<TdsRequest> {
        let mars = self.mars.as_ref().ok_or_else(|| {
            UsageError(
                "MARS is not enabled on this connection; enable `mars_enabled` in ClientContext"
                    .to_string(),
            )
        })?;
        if mars.is_dead() {
            return Err(crate::error::Error::ConnectionClosed(
                "Cannot create MARS request on a closed or broken connection".to_string(),
            ));
        }
        Ok(TdsRequest::new(Arc::clone(mars), mars.current_generation()))
    }

    /// Convenience helper that creates a [`TdsRequest`] and executes `sql` on it.
    pub async fn execute_request<'a>(
        &self,
        sql: String,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<(TdsRequest, StatementResult)> {
        let mut req = self.create_request()?;
        let res = req.execute(sql, options).await?;
        Ok((req, res))
    }

    /// Arms `RESETCONNECTION` (or `RESETCONNECTIONSKIPTRAN`) on a MARS connection
    /// after atomically verifying no active requests or dirty-drop cleanup tasks
    /// remain, and revoking all idle [`TdsRequest`] handles.
    ///
    /// On a connection that broke while idle it succeeds without arming anything:
    /// the next request's recovery login restores only the initial session state,
    /// which is what the reset would have left.
    ///
    /// # Errors
    /// [`UsageError`](crate::error::Error::UsageError) without MARS, while a
    /// request, a dropped request's cleanup, another reset, or a recovery is in
    /// progress (see [`wait_for_mars_idle`](Self::wait_for_mars_idle));
    /// [`ConnectionClosed`](crate::error::Error::ConnectionClosed) once the
    /// connection is closed or broken beyond recovery.
    pub fn try_prepare_reset_connection(&mut self, preserve_transaction: bool) -> TdsResult<()> {
        let mars = self.mars.clone().ok_or_else(|| {
            UsageError("try_prepare_reset_connection requires a MARS-enabled connection".into())
        })?;
        self.release_mars_primary_session_if_clean();
        mars.try_prepare_reset(preserve_transaction)?;
        if !preserve_transaction {
            self.execution_context.set_transaction_descriptor(0);
        }
        mars.sync_negotiated_and_env(&mut self.negotiated_settings);
        Ok(())
    }

    /// Waits until no other MARS request or dropped request's cleanup is active,
    /// so a pool can reset or recycle the connection instead of discarding it
    /// while a dropped request's session settles in the background. Returns at
    /// once without MARS or on a connection that broke while idle.
    ///
    /// # Errors
    /// [`UsageError`](crate::error::Error::UsageError) at once if this client's
    /// own command is unfinished, since only this client can finish it;
    /// [`TimeoutError`](crate::error::Error::TimeoutError) or
    /// [`OperationCancelledError`](crate::error::Error::OperationCancelledError)
    /// when `timeout_sec` (`None` or `0` waits indefinitely) or `cancel` ends
    /// the wait; [`ConnectionClosed`](crate::error::Error::ConnectionClosed) once
    /// the connection is closed or broken beyond recovery.
    pub async fn wait_for_mars_idle(
        &mut self,
        timeout_sec: Option<u32>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        let Some(mars) = self.mars.clone() else {
            return Ok(());
        };
        self.release_mars_primary_session_if_clean();
        if self
            .mars_state
            .as_ref()
            .is_some_and(|state| state.is_child_session || state.primary_token.is_some())
        {
            return Err(UsageError(
                "Cannot wait for the MARS connection to become idle while this client's own \
                 command is unfinished; drain or close it first"
                    .into(),
            ));
        }
        mars.wait_until_idle(
            crate::connection::mars::command_deadline(timeout_sec),
            cancel,
        )
        .await
    }

    /// Atomically verifies no active requests or dirty-drop cleanup tasks remain
    /// on a MARS connection and revokes all idle [`TdsRequest`] handles.
    ///
    /// Pool recyclers call this on both `Reset` and `Ping` paths so no stale
    /// request handle from a prior borrower can survive pool return.
    pub fn try_revoke_if_idle(&mut self) -> TdsResult<()> {
        if let Some(mars) = self.mars.clone() {
            self.release_mars_primary_session_if_clean();
            mars.try_revoke_if_idle()?;
        }
        Ok(())
    }

    /// Number of idle `[MC-SMP]` sessions currently held in the MARS session cache.
    pub fn mars_cached_session_count(&self) -> usize {
        self.mars
            .as_ref()
            .map_or(0, |mars| mars.cached_session_count())
    }

    /// Receive-window growth steps granted so far to this MARS connection's
    /// `[MC-SMP]` sessions; `None` without MARS.
    #[cfg(feature = "test-util")]
    pub fn mars_window_growths(&self) -> Option<u64> {
        self.mars.as_ref().map(|mars| mars.window_growths())
    }

    /// Sessions this MARS connection settled without parser state, by kind;
    /// `None` without MARS.
    #[cfg(feature = "test-util")]
    pub fn mars_unparsed_settlements(
        &self,
    ) -> Option<crate::connection::mars::MarsSettlementCounts> {
        self.mars.as_ref().map(|mars| mars.unparsed_settlements())
    }

    /// Whether the MARS connection's environment awaits a resync, and whether
    /// its session recovery was disabled; `None` without MARS.
    #[cfg(feature = "test-util")]
    pub fn mars_env_uncertain_and_recovery_disabled(&self) -> Option<(bool, bool)> {
        self.mars.as_ref().map(|mars| {
            (
                mars.is_env_state_uncertain(),
                mars.session_recovery_disabled(),
            )
        })
    }

    /// Aborts the MARS connection's physical transport as a network failure
    /// would; does nothing without MARS.
    #[cfg(feature = "test-util")]
    pub fn abort_mars_transport(&self) {
        if let Some(mars) = &self.mars {
            mars.abort_transport();
        }
    }

    /// Whether the MARS connection broke while idle and waits for the next
    /// request to recover it; `false` without MARS.
    #[cfg(feature = "test-util")]
    pub fn mars_awaits_recovery(&self) -> bool {
        self.mars
            .as_ref()
            .is_some_and(|mars| mars.awaits_recovery())
    }

    /// Number of currently active MARS requests (including dirty-drop cleanup tasks).
    pub fn active_mars_request_count(&self) -> usize {
        self.mars
            .as_ref()
            .map_or(0, |mars| mars.active_request_count())
    }

    /// Whether the server closed the `[MC-SMP]` session this client's command
    /// runs on; `false` without one.
    #[cfg(feature = "test-util")]
    pub fn mars_session_closed_by_server(&self) -> bool {
        self.transport
            .as_network()
            .is_some_and(NetworkTransport::smp_closed_by_server)
    }

    fn mars_for_shared_transaction(&self, method: &str) -> TdsResult<&Arc<MarsConnection>> {
        let mars = self
            .mars
            .as_ref()
            .ok_or_else(|| UsageError(format!("{method} requires a MARS-enabled connection")))?;
        if self.mars_state.as_ref().is_some_and(|s| s.is_child_session) {
            return Err(UsageError(format!(
                "Cannot call {method} on a MARS child session; use the mutable transaction \
                 methods (begin_transaction, commit_transaction, rollback_transaction, \
                 save_transaction) or call {method} on the primary client"
            )));
        }
        if self.has_active_streamed_write() {
            return Err(UsageError(format!(
                "Cannot call {method} while a streamed parameter write is active on this client"
            )));
        }
        if self
            .mars_state
            .as_ref()
            .is_some_and(|s| s.primary_reset_guard.is_some())
        {
            return Err(UsageError(format!(
                "Cannot call {method} while this client carries an unsettled connection reset"
            )));
        }
        Ok(mars)
    }

    /// Begins a shared connection-scoped transaction on the primary MARS client via `&self`.
    ///
    /// Fails with [`UsageError`] on a MARS child session (`MarsSessionLease` or
    /// `TdsRequest::acquire_session_mut`), where `&self` cannot settle that
    /// session's carrier guard or framing tail; use the mutable transaction
    /// methods (or `TdsRequest::begin_transaction_*` / `MarsHandle::execute_shared_transaction_request`)
    /// there instead. The server's informational messages for the request are
    /// discarded, as `&self` leaves nowhere to keep them; use
    /// [`Self::begin_transaction`] or a `TdsRequest` to read them.
    pub async fn begin_transaction_shared<'a>(
        &self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let mars = self.mars_for_shared_transaction("begin_transaction_shared")?;
        let opts = options.into();
        mars.execute_shared_transaction_request(
            TransactionManagementType::Begin(CreateTxnParams {
                level: isolation_level,
                name,
            }),
            opts,
            &std::sync::Weak::new(),
        )
        .await
    }

    /// Commits the shared connection-scoped transaction on the primary MARS client via `&self`.
    ///
    /// Fails with [`UsageError`] on a MARS child session; see
    /// [`Self::begin_transaction_shared`].
    pub async fn commit_transaction_shared<'a>(
        &self,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let mars = self.mars_for_shared_transaction("commit_transaction_shared")?;
        let opts = options.into();
        mars.execute_shared_transaction_request(
            TransactionManagementType::Commit {
                name,
                create_txn_params: None,
            },
            opts,
            &std::sync::Weak::new(),
        )
        .await
    }

    /// Rolls back the shared connection-scoped transaction on the primary MARS client via `&self`.
    ///
    /// Fails with [`UsageError`] on a MARS child session; see
    /// [`Self::begin_transaction_shared`].
    pub async fn rollback_transaction_shared<'a>(
        &self,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let mars = self.mars_for_shared_transaction("rollback_transaction_shared")?;
        let opts = options.into();
        mars.execute_shared_transaction_request(
            TransactionManagementType::Rollback {
                name,
                create_txn_params: None,
            },
            opts,
            &std::sync::Weak::new(),
        )
        .await
    }

    /// Creates a transaction savepoint on the primary MARS client via `&self`.
    ///
    /// Fails with [`UsageError`] on a MARS child session; see
    /// [`Self::begin_transaction_shared`].
    pub async fn save_transaction_shared(&self, name: String) -> TdsResult<()> {
        let mars = self.mars_for_shared_transaction("save_transaction_shared")?;
        mars.execute_shared_transaction_request(
            TransactionManagementType::Save(name),
            ExecuteOptions::default(),
            &std::sync::Weak::new(),
        )
        .await
    }

    /// Returns the connection's current database: on a MARS connection, what the
    /// requests that have ended left it in, as far as their responses show (see
    /// `docs/mars-design.md`); otherwise the same as [`database`](Self::database).
    /// [`is_environment_known`](Self::is_environment_known) says whether it is
    /// known to be the server's.
    pub fn current_database(&self) -> Cow<'_, str> {
        if let Some(mars) = &self.mars {
            Cow::Owned(mars.with_env(|env| env.database.clone()))
        } else {
            Cow::Borrowed(&self.negotiated_settings.database)
        }
    }

    /// Returns the connection's current language; see
    /// [`current_database`](Self::current_database).
    pub fn current_language(&self) -> Cow<'_, str> {
        if let Some(mars) = &self.mars {
            Cow::Owned(mars.with_env(|env| env.language.clone()))
        } else {
            Cow::Borrowed(&self.negotiated_settings.language)
        }
    }

    /// Returns the connection's current character set; see
    /// [`current_database`](Self::current_database) and [`char_set`](Self::char_set).
    pub fn current_char_set(&self) -> Option<Cow<'_, str>> {
        if let Some(mars) = &self.mars {
            mars.with_env(|env| env.char_set.clone()).map(Cow::Owned)
        } else {
            self.negotiated_settings
                .char_set
                .as_deref()
                .map(Cow::Borrowed)
        }
    }

    /// Whether [`current_database`](Self::current_database),
    /// [`current_language`](Self::current_language) and
    /// [`current_char_set`](Self::current_char_set) are known to be the server's.
    /// Always without MARS. On a MARS connection, `false` after a change that
    /// overlapped another request, or a response abandoned unread, until a request
    /// admitted alone asks the server, because SQL Server copies a request's whole
    /// environment back when it ends (`docs/protocols/spec-ambiguities.md`,
    /// `MS-TDS 2.2.7.9` under MARS).
    pub fn is_environment_known(&self) -> bool {
        self.mars
            .as_ref()
            .is_none_or(|mars| !mars.is_env_state_uncertain())
    }

    /// Whether the request this client serves has run alone so far: no other
    /// request on its MARS connection was running when it was admitted, and none
    /// has been admitted since. A `MarsSessionLease`'s request is the lease, from
    /// its checkout. The primary client's is its latest command, from that
    /// command's admission, and stays so once the response has ended and the
    /// session is given back, until the next command is admitted: a check right
    /// after a SET's response answers for that SET. A transaction request the
    /// primary sends runs on a session of its own, so it counts as another
    /// request. Always without MARS. SQL Server copies a request's whole
    /// environment back when it ends, SET options included, with no `ENVCHANGE`
    /// (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.7.9` under MARS), so a
    /// SET option set while another request runs may be undone when that one
    /// ends; checked once the SET's response has ended, `true` means it is final.
    pub fn has_run_alone(&self) -> bool {
        match (&self.mars, &self.mars_state) {
            (Some(mars), Some(state)) => !mars.lifecycle.overlapped_now(state.request_interval),
            _ => true,
        }
    }

    pub(crate) fn arm_mars_reset_carrier(
        &mut self,
        mode: ResetConnectionMode,
        on_reset_enqueued: Arc<dyn Fn() + Send + Sync>,
    ) {
        if let Some(state) = self.mars_state.as_mut() {
            state.reset_acked = false;
        }
        self.transport.as_writer().set_reset_mode(mode);
        self.reset_state = ResetAckState::Armed(mode);
        if let Some(net) = self.transport.as_network_mut() {
            net.set_on_reset_enqueued(Some(on_reset_enqueued));
        }
    }

    pub(crate) fn mars_reset_was_acknowledged(&self) -> bool {
        self.mars_state
            .as_ref()
            .is_some_and(|state| state.reset_acked)
    }

    /// Takes the record that this session's carried reset was withdrawn.
    pub(crate) fn take_mars_reset_withdrawn(&mut self) -> bool {
        self.mars_state
            .as_mut()
            .is_some_and(|state| std::mem::take(&mut state.reset_withdrawn))
    }

    /// Whether this session's request ran inside a transaction or changed one.
    /// The descriptor is the one its last request was dispatched with, so a
    /// sibling's later `BEGIN` does not count.
    pub(crate) fn mars_request_in_transaction(&self) -> bool {
        self.execution_context.get_transaction_descriptor() != 0
            || self
                .mars_state
                .as_ref()
                .is_some_and(|state| state.txn_envchange_applied)
    }

    /// Stamps the next request with the transaction descriptor its `ALL_HEADERS`
    /// carry (`MS-TDS 2.2.5.3.2`). On MARS the descriptor is connection-wide, so
    /// the guard holds `txn_barrier` for reading until the request's end-of-message
    /// is sent, keeping a transaction manager request on another session from
    /// changing it in between, and the request is refused while another session's
    /// bulk copy holds the internal transaction claim. Take it after any nested
    /// request (an Always Encrypted describe or an orphan unprepare) is sent: a
    /// second read lock on the same task waits behind a queued writer.
    ///
    /// The wait for a transaction manager request holding the barrier is bounded
    /// by `send_timeout` and `cancel`, and charged both to `send_timeout`, the
    /// budget the request's packet writer starts with afterwards, and to the
    /// response's `remaining_request_timeout`: a caller that measures its send
    /// against that budget starts measuring after this returns.
    pub(crate) async fn stamp_mars_transaction(
        &mut self,
        send_timeout: &mut Option<u32>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<Option<OwnedRwLockReadGuard<()>>> {
        self.stamp_mars_transaction_within(send_timeout, None, cancel)
            .await
    }

    /// [`Self::stamp_mars_transaction`] for a request also bound by an absolute
    /// `deadline`, which bounds the wait too.
    pub(crate) async fn stamp_mars_transaction_within(
        &mut self,
        send_timeout: &mut Option<u32>,
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<Option<OwnedRwLockReadGuard<()>>> {
        let Some(mars) = self.mars.as_ref() else {
            return Ok(None);
        };
        debug_assert!(
            !self.mars_primary_idle(),
            "a MARS primary command must be admitted before it sends"
        );
        mars.check_internal_transaction(self.internal_txn_owner())?;
        let started = tokio::time::Instant::now();
        let budget = send_timeout
            .and_then(NonZeroU32::new)
            .map(|seconds| started + Duration::from_secs(u64::from(seconds.get())));
        let wait_deadline = match (budget, deadline.map(tokio::time::Instant::from_std)) {
            (Some(budget), Some(deadline)) => Some(budget.min(deadline)),
            (budget, deadline) => budget.or(deadline),
        };
        let guard = mars.read_txn_barrier(wait_deadline, cancel).await?;
        let waited = started.elapsed();
        if budget.is_some() {
            *send_timeout = Self::deduct_timeout(*send_timeout, waited)
                .into_timeout()?
                .seconds();
        }
        if let Some(remaining) = self.remaining_request_timeout.as_mut() {
            *remaining = remaining.saturating_sub(waited);
        }
        self.execution_context
            .set_transaction_descriptor(mars.current_transaction_descriptor());
        Ok(Some(guard))
    }

    fn internal_txn_owner(&self) -> &std::sync::Weak<()> {
        static NONE: std::sync::Weak<()> = std::sync::Weak::new();
        self.mars_state
            .as_ref()
            .map_or(&NONE, |state| &state.internal_txn_owner)
    }

    /// Records the time this session client's command spent being admitted, so
    /// the command's budget covers it.
    pub(crate) fn charge_mars_admission(&mut self, elapsed: Duration) {
        if let Some(state) = self.mars_state.as_mut() {
            state.admission_elapsed = elapsed;
        }
    }

    /// Drops the admission time a session client would charge its next command,
    /// for a caller whose own deadline is that command's only budget: a bulk
    /// copy whose timeout started, which counts the admission when it started
    /// before the session was acquired.
    pub(crate) fn clear_mars_admission_charge(&mut self) {
        if let Some(state) = self.mars_state.as_mut() {
            state.admission_elapsed = Duration::ZERO;
        }
    }

    /// Claims the MARS connection for one batch of a bulk copy's internal
    /// transaction; requests from other sessions are refused until the returned
    /// claim drops, which retires the connection if the batch's transaction may
    /// still be open then (see [`InternalTransactionClaim`]). `None` on a
    /// connection without MARS.
    ///
    /// Requests that finished or were dropped while their sessions still settle
    /// are not the application's to finish: the claim waits for those
    /// settlements, until `deadline`, instead of refusing.
    pub(crate) async fn claim_internal_mars_transaction(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> TdsResult<Option<InternalTransactionClaim>> {
        let Some(mars) = self.mars.clone() else {
            return Ok(None);
        };
        mars.wait_for_settlements(deadline, None).await?;
        let Some(state) = self.mars_state.as_mut() else {
            return Ok(None);
        };
        // A session client is checked out under its own admission; the primary
        // holds one only while a command is running.
        let own_requests = if state.is_child_session {
            1
        } else {
            usize::from(state.primary_token.is_some())
        };
        let claim = mars.claim_internal_transaction(own_requests)?;
        state.internal_txn_owner = Arc::downgrade(&claim);
        Ok(Some(InternalTransactionClaim::new(mars, claim)))
    }

    pub(crate) fn begin_mars_operation(&mut self) {
        if let Some(state) = self.mars_state.as_mut() {
            state.operation_in_flight = true;
        }
    }

    pub(crate) fn end_mars_operation(&mut self) {
        if let Some(state) = self.mars_state.as_mut() {
            state.operation_in_flight = false;
        }
    }

    pub(crate) fn set_mars_in_request_command(&mut self, in_request_command: bool) {
        if let Some(state) = self.mars_state.as_mut() {
            state.in_request_command = in_request_command;
        }
    }

    pub(crate) fn set_mars_skip_resync_at_env_version(&mut self, version: Option<u64>) {
        if let Some(state) = self.mars_state.as_mut() {
            state.skip_resync_at_env_version = version;
        }
    }

    /// A `TdsRequest` operation on this session never returned: its future
    /// was dropped mid-send or mid-response.
    pub(crate) fn mars_operation_interrupted(&self) -> bool {
        self.mars_state
            .as_ref()
            .is_some_and(|state| state.operation_in_flight)
    }

    /// How this client's `[MC-SMP]` session is settled before it is cached
    /// again; a session client without one only closes.
    pub(crate) fn smp_settlement(&self) -> SmpSettlement {
        self.transport
            .as_network()
            .map_or(SmpSettlement::Close, NetworkTransport::smp_settlement)
    }

    /// A request session that never touched the shared transaction can fail on
    /// its own: the session is settled when its request lets it go, which ends
    /// the connection only if the failed request may still be running there.
    fn mars_failure_is_session_local(&self) -> bool {
        self.mars_state
            .as_ref()
            .is_some_and(|state| state.is_child_session)
            && !self.mars_request_in_transaction()
    }

    pub(crate) fn take_network_transport_for_mars_cache(&mut self) -> Option<NetworkTransport> {
        let template = self.mars.as_ref()?.template();
        let placeholder =
            AnyTransport::network(NetworkTransport::from_smp_template_parked(&template));
        let taken = std::mem::replace(&mut self.transport, placeholder);
        taken.into_network()
    }

    pub(crate) fn take_network_transport_with_template(
        &mut self,
        template: &crate::connection::transport::network_transport::SmpTransportTemplate,
    ) -> Option<NetworkTransport> {
        let placeholder =
            AnyTransport::network(NetworkTransport::from_smp_template_parked(template));
        let taken = std::mem::replace(&mut self.transport, placeholder);
        taken.into_network()
    }

    pub(crate) fn can_cache_mars_client(&self) -> bool {
        let is_child = self
            .mars_state
            .as_ref()
            .is_some_and(|state| state.is_child_session);
        if !is_child {
            return false;
        }
        #[cfg(feature = "test-util")]
        if self.reset_ack_filter.is_some() {
            return false;
        }
        self.transport
            .as_network()
            .is_some_and(|net| !net.has_unapplied_attention_settlement())
    }

    /// Resets per-command state and breaks the `Arc<MarsConnection>` back-link
    /// so this child `TdsClient` can sit idle in `MarsSessionCache` without a
    /// reference cycle or leaking prior query state across requests.
    pub(crate) fn prepare_for_mars_cache(&mut self) {
        fn clear_vec_capped<T>(v: &mut Vec<T>) {
            v.clear();
            if v.capacity() > 16 {
                v.shrink_to(0);
            }
        }
        fn clear_map_capped<K, V>(m: &mut HashMap<K, V>) {
            if m.capacity() > 16 {
                *m = HashMap::new();
            } else {
                m.clear();
            }
        }
        static EMPTY_METADATA: std::sync::OnceLock<Arc<ColMetadataToken>> =
            std::sync::OnceLock::new();

        // Exhaustive destructuring ensures any field added to `TdsClient` must
        // be explicitly reset or justified for reuse.
        let Self {
            transport,
            negotiated_settings: _,
            execution_context,
            recovery_context: _,
            mars,
            mars_state,
            reset_state,
            current_metadata,
            current_data_classification,
            current_decryptor,
            buffered_row_support,
            count_map,
            requests_admitted,
            last_transaction_request_began,
            last_rows_affected,
            dml_result_counts,
            prepared_batch,
            batch_error_mode,
            statement_error_completion_pending,
            failed_statement_done_pending,
            row_set_errors,
            row_set_error_tokens,
            row_set_error_bytes,
            last_result_row_count,
            return_values,
            info_messages,
            next_diagnostic_ordinal,
            code_page_conversion_loss,
            prepared_param_encryption,
            query_metadata_cache,
            describe_round_trips,
            output_param_ceks,
            output_names_by_ordinal,
            last_return_status,
            current_result_set_has_been_read_till_end,
            current_result_ended_with_done_in_proc,
            current_command_ce_setting,
            pending_capture,
            pending_prepared_param_encryption,
            next_statement_id,
            prepared_handles,
            remaining_request_timeout,
            cancel_handle,
            interrupted_read_settled,
            discarding_response,
            empty_metadata,
            active_row_read_state,
            spare_row_pause,
            spare_plp_pause,
            row_already_positioned,
            parked_token,
            #[cfg(test)]
            reconnect_elapsed_for_test,
            streamed_write_state,
            #[cfg(feature = "test-util")]
            reset_ack_filter,
        } = self;

        *mars = None;
        if let Some(net) = transport.as_network_mut() {
            net.release_smp_recv_arena();
        }
        execution_context.reset_for_mars_reuse();
        if let Some(state) = mars_state.as_mut() {
            state.reset_for_reuse();
        }
        *reset_state = ResetAckState::Idle;
        *current_metadata = None;
        *current_data_classification = None;
        *current_decryptor = None;
        *buffered_row_support = None;
        clear_map_capped(count_map);
        *requests_admitted = 0;
        *last_transaction_request_began = false;
        *last_rows_affected = -1;
        clear_vec_capped(dml_result_counts);
        *prepared_batch = None;
        *batch_error_mode = BatchErrorMode::Abort;
        *statement_error_completion_pending = false;
        *failed_statement_done_pending = false;
        clear_vec_capped(row_set_errors);
        *row_set_error_tokens = 0;
        *row_set_error_bytes = 0;
        *last_result_row_count = None;
        clear_vec_capped(return_values);
        clear_vec_capped(info_messages);
        *next_diagnostic_ordinal = 0;
        *code_page_conversion_loss = false;
        clear_map_capped(prepared_param_encryption);
        query_metadata_cache.clear();
        *describe_round_trips = 0;
        clear_map_capped(output_param_ceks);
        clear_vec_capped(output_names_by_ordinal);
        *last_return_status = ReturnStatus::NotReceived;
        *current_result_set_has_been_read_till_end = false;
        *current_result_ended_with_done_in_proc = false;
        *current_command_ce_setting =
            crate::connection::client_context::ExecutionColumnEncryptionSetting::default();
        *pending_capture = None;
        *pending_prepared_param_encryption = None;
        *next_statement_id = 0;
        clear_map_capped(prepared_handles);
        *remaining_request_timeout = None;
        *cancel_handle = None;
        *interrupted_read_settled = false;
        *discarding_response = false;
        debug_assert!(empty_metadata.is_empty());
        *active_row_read_state = ActiveRowReadState::Idle;
        // Retain the `Box<RowPauseState>` allocation while releasing the prior
        // query's column metadata and any CEK table it referenced.
        if let Some(spare) = spare_row_pause.as_mut() {
            let empty =
                Arc::clone(EMPTY_METADATA.get_or_init(|| Arc::new(ColMetadataToken::default())));
            **spare = RowPauseState {
                next_column_index: 0,
                metadata: empty,
                nbc_null_bitmap: None,
                decryptor: None,
            };
        }
        *spare_plp_pause = None;
        *row_already_positioned = false;
        *parked_token = None;
        #[cfg(test)]
        {
            *reconnect_elapsed_for_test = None;
        }
        *streamed_write_state = StreamedWriteState::Idle;
        #[cfg(feature = "test-util")]
        {
            *reset_ack_filter = None;
        }
    }

    pub(crate) fn reattach_cached_mars_client(
        &mut self,
        mars: Arc<MarsConnection>,
        txn_descriptor: u64,
        request: Option<RequestInterval>,
    ) {
        self.mars = Some(mars);
        self.execution_context
            .set_transaction_descriptor(txn_descriptor);
        if let Some(state) = self.mars_state.as_mut() {
            state.request_interval = request;
        }
    }

    pub(crate) fn mars_synced_env_version(&self) -> Option<u64> {
        self.mars_state
            .as_ref()
            .and_then(|state| state.synced_env_version)
    }

    pub(crate) fn set_mars_synced_env_version(&mut self, version: Option<u64>) {
        if let Some(state) = self.mars_state.as_mut() {
            state.synced_env_version = version;
        }
    }

    pub(crate) fn install_mars_lease(
        &mut self,
        token: ActiveRequestToken,
        reset_guard: Option<ResetCarrierGuard>,
        checkout_generation: u64,
    ) {
        if let Some(state) = self.mars_state.as_mut() {
            state.lease_token = Some(token);
            state.lease_reset_guard = reset_guard;
            state.lease_checkout_generation = checkout_generation;
        }
    }

    pub(crate) fn take_mars_lease_parts(
        &mut self,
    ) -> Option<(
        Arc<MarsConnection>,
        Option<ActiveRequestToken>,
        Option<ResetCarrierGuard>,
    )> {
        let mars = Arc::clone(self.mars.as_ref()?);
        let (token, guard) = match self.mars_state.as_mut() {
            Some(state) => (state.lease_token.take(), state.lease_reset_guard.take()),
            None => (None, None),
        };
        Some((mars, token, guard))
    }

    #[inline]
    pub(crate) fn sync_mars_lease_post_token_state(&mut self) {
        if let Some(state) = self.mars_state.as_deref()
            && state.lease_reset_guard.is_some()
        {
            self.sync_mars_lease_post_token_state_cold();
        }
    }

    #[cold]
    #[inline(never)]
    fn sync_mars_lease_post_token_state_cold(&mut self) {
        let Some(state) = self.mars_state.as_deref_mut() else {
            return;
        };
        if state.reset_withdrawn {
            state.reset_withdrawn = false;
            if let Some(guard) = state.lease_reset_guard.take() {
                guard.release_withdrawn();
            }
        } else if state.reset_acked
            && let Some(guard) = state.lease_reset_guard.as_mut()
        {
            guard.mark_acknowledged();
        }
    }

    #[cfg(test)]
    pub(crate) fn mars_lease_reset_mode(&self) -> Option<ResetConnectionMode> {
        self.mars_state.as_ref().and_then(|state| {
            state
                .lease_reset_guard
                .as_ref()
                .map(ResetCarrierGuard::mode)
        })
    }

    #[cfg(test)]
    pub(crate) fn set_mars_reset_acked_for_test(&mut self) {
        if let Some(state) = self.mars_state.as_mut() {
            state.reset_acked = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_mars_reset_withdrawn_for_test(&mut self) {
        if let Some(state) = self.mars_state.as_mut() {
            state.reset_withdrawn = true;
            if let Some(guard) = state.lease_reset_guard.as_ref() {
                guard.dispatched_hook()();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn trigger_reset_ack_for_test(&mut self) {
        self.on_reset_connection_ack();
    }

    #[cfg(test)]
    pub(crate) fn install_spare_row_pause_for_test(
        &mut self,
        metadata: Arc<ColMetadataToken>,
    ) -> *const RowPauseState {
        let boxed = Box::new(RowPauseState {
            next_column_index: 1,
            metadata,
            nbc_null_bitmap: None,
            decryptor: None,
        });
        let ptr = std::ptr::from_ref(boxed.as_ref());
        self.spare_row_pause = Some(boxed);
        ptr
    }

    #[cfg(test)]
    pub(crate) fn spare_row_pause_ptr_for_test(&self) -> Option<*const RowPauseState> {
        self.spare_row_pause
            .as_deref()
            .map(std::ptr::from_ref::<RowPauseState>)
    }

    #[cfg(test)]
    pub(crate) fn push_dml_counts_for_test(&mut self, count: usize) {
        self.dml_result_counts.extend(0..count as i64);
    }

    #[cfg(test)]
    pub(crate) fn dml_counts_capacity_for_test(&self) -> usize {
        self.dml_result_counts.capacity()
    }

    #[cfg(test)]
    pub(crate) fn insert_count_map_for_test(&mut self) {
        self.count_map.insert(CurrentCommand::Select, 1);
    }

    #[cfg(test)]
    pub(crate) fn count_map_stats_for_test(&self) -> (usize, usize) {
        (self.count_map.len(), self.count_map.capacity())
    }

    #[cfg(test)]
    pub(crate) fn insert_prepared_handles_for_test(&mut self, count: usize) {
        for i in 1..=count as u64 {
            self.prepared_handles
                .insert(StatementId::from_raw(i), i as i32);
        }
    }

    #[cfg(test)]
    pub(crate) fn prepared_handles_capacity_for_test(&self) -> usize {
        self.prepared_handles.capacity()
    }

    pub(crate) fn mars_lease_is_generation_current(&self) -> bool {
        let Some(mars) = self.mars.as_ref() else {
            return false;
        };
        let checkout = self
            .mars_state
            .as_ref()
            .map_or(0, |state| state.lease_checkout_generation);
        mars.current_generation() == checkout
    }

    pub(crate) fn mars_lease_is_from(&self, expected: &Arc<MarsConnection>) -> bool {
        self.mars
            .as_ref()
            .is_some_and(|mars| Arc::ptr_eq(mars, expected))
    }

    pub(crate) fn has_active_streamed_write(&self) -> bool {
        !matches!(self.streamed_write_state, StreamedWriteState::Idle)
    }

    pub(crate) fn clear_dead_open_state(&mut self) {
        self.execution_context.set_has_open_batch(false);
        self.current_metadata = None;
        self.current_result_set_has_been_read_till_end = true;
        self.streamed_write_state = StreamedWriteState::Idle;
        self.active_row_read_state = ActiveRowReadState::Idle;
        self.row_already_positioned = false;
        self.parked_token = None;
        self.abort_pending_prepare_capture();
        self.reset_statement_walk_state();
    }

    pub(crate) fn commit_mars_batch_env_if_dirty(&mut self) {
        let (Some(mars), Some(state)) = (self.mars.as_ref(), self.mars_state.as_mut()) else {
            return;
        };
        let changed = std::mem::take(&mut state.batch_env);
        if changed.any() {
            mars.commit_batch_env(state.request_interval, changed, &self.negotiated_settings);
        }
    }

    /// Records the interval of the request this MARS session client serves.
    pub(crate) fn bind_mars_request(&mut self, request: Option<RequestInterval>) {
        if let Some(state) = self.mars_state.as_mut() {
            state.request_interval = request;
        }
    }

    pub(crate) fn abort_mars_batch_env_if_dirty(&mut self) {
        let (Some(mars), Some(state)) = (self.mars.as_ref(), self.mars_state.as_mut()) else {
            return;
        };
        if std::mem::take(&mut state.batch_env).any() {
            mars.abort_batch_env_mutation();
        }
    }

    /// Resets per-command MARS flags at a new command boundary on the primary
    /// client or a retained session lease. Aborts any `batch_env` left dirty by
    /// a prior command that ended abnormally without `close_query`.
    pub(super) fn reset_mars_command_state(&mut self) {
        self.abort_mars_batch_env_if_dirty();
        if let Some(state) = self.mars_state.as_mut() {
            state.reset_for_command();
        }
    }

    pub(crate) async fn execute_internal_resync<'a>(
        &mut self,
        sql_command: String,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<StatementResult> {
        self.execute_batch(sql_command, options, false).await
    }

    pub(crate) async fn execute_transaction_request_mars_direct(
        &mut self,
        transaction_params: TransactionManagementType,
        options: ExecuteOptions<'_>,
        operation_deadline: Option<Instant>,
    ) -> (TdsResult<()>, bool) {
        if let Some(state) = self.mars_state.as_mut() {
            state.in_tm_request = true;
        }
        let res = self
            .execute_transaction_request_raw(
                transaction_params,
                options.timeout,
                options.cancel,
                operation_deadline,
            )
            .await;
        if let Some(state) = self.mars_state.as_mut() {
            state.in_tm_request = false;
        }
        res
    }

    /// Whether this is a MARS primary holding its command's admission.
    fn mars_primary_admitted(&self) -> bool {
        self.mars_state
            .as_ref()
            .is_some_and(|s| !s.is_child_session && s.primary_token.is_some())
    }

    /// Starts a public call that gives the primary's session back when it
    /// returns (see [`PrimaryCall`]). A command, or a call that ends the response,
    /// discards an earlier primary call's interruption.
    ///
    /// On a MARS child session (`MarsSessionLease` or `acquire_session_mut`), an
    /// earlier dropped call leaves the session permanently poisoned until it is
    /// released or settled, so every subsequent call fails immediately with
    /// [`UsageError`] instead of running on lost parser or send state.
    pub(in crate::connection) fn primary_call(&mut self) -> TdsResult<PrimaryCall<'_>> {
        if self
            .mars_state
            .as_ref()
            .is_some_and(|state| state.is_child_session && state.call_interrupted)
        {
            return Err(crate::error::Error::UsageError(
                "An earlier call on this MARS session was interrupted before it returned; \
                 release this session before running another operation"
                    .to_string(),
            ));
        }
        let tracked = self.mars_state.as_mut().is_some_and(|state| {
            let outermost = !state.operation_in_flight;
            if outermost {
                state.operation_in_flight = true;
                state.call_interrupted = false;
            }
            outermost
        });
        Ok(PrimaryCall {
            client: self,
            tracked,
        })
    }

    /// [`Self::primary_call`] for a call that continues the current response,
    /// which first reports an earlier call's interruption (see
    /// [`Self::report_interrupted_call`]).
    pub(in crate::connection) fn primary_read(&mut self) -> TdsResult<PrimaryCall<'_>> {
        self.report_interrupted_call()?;
        self.primary_call()
    }

    /// Fails a call that would continue a response after an earlier call on this
    /// MARS client was dropped mid-operation.
    ///
    /// On the primary client the interrupted session was already detached and
    /// settled, so the interruption is reported once. On a child session
    /// (`MarsSessionLease` or `acquire_session_mut`) the client still holds the
    /// interrupted session, so the poison sticks until the session is released
    /// or settled by its owning `TdsRequest`.
    pub(in crate::connection) fn report_interrupted_call(&mut self) -> TdsResult<()> {
        let Some(state) = self.mars_state.as_mut() else {
            return Ok(());
        };
        if state.is_child_session {
            if state.call_interrupted {
                return Err(crate::error::Error::UsageError(
                    "An earlier call on this MARS session was interrupted before it returned; \
                     release this session before running another operation"
                        .to_string(),
                ));
            }
            return Ok(());
        }
        if std::mem::take(&mut state.call_interrupted) {
            return Err(crate::error::Error::UsageError(
                "An earlier call on this MARS connection was interrupted before it returned; \
                 its results were discarded"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Settles what a call dropped mid-operation left behind: its parser and send
    /// state went with its future. A primary's session is settled at once from
    /// transport facts, as a dropped command's is, open result set or not, and
    /// the next read reports the interruption. A child session stays marked in
    /// flight (so releasing the lease or returning to `TdsRequest` settles it
    /// from transport facts) and is poisoned via `call_interrupted` so direct
    /// calls on it fail immediately instead of running on corrupted state.
    fn settle_interrupted_call(&mut self) {
        let Some(state) = self.mars_state.as_mut() else {
            return;
        };
        if state.is_child_session {
            state.call_interrupted = true;
            return;
        }
        state.operation_in_flight = false;
        state.call_interrupted = true;
        self.release_mars_primary_session(PrimaryRelease::Interrupted);
    }

    /// Whether this is a MARS primary between commands: its transport is a
    /// parked placeholder, and a command must be admitted to get a session.
    fn mars_primary_idle(&self) -> bool {
        self.mars_state
            .as_ref()
            .is_some_and(|s| !s.is_child_session && s.primary_token.is_none())
    }

    /// Holds the primary's session and admission until the returned guard drops
    /// (see [`PrimarySessionHold`]); `None` on session clients and without MARS.
    fn hold_mars_primary_session(&self) -> Option<PrimarySessionHold> {
        self.mars_state
            .as_ref()
            .and_then(|state| state.session_hold.as_ref())
            .map(PrimarySessionHold::new)
    }

    fn mars_primary_session_held(&self) -> bool {
        self.mars_state
            .as_ref()
            .and_then(|state| state.session_hold.as_ref())
            .is_some_and(|hold| hold.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Returns the primary MARS `TdsClient`'s checked-out SMP session to the
    /// 10-session cache once its batch/command finishes cleanly.
    ///
    /// This is where the primary's response ends. It runs where a response ends
    /// without the transport being touched again (the last row set's DONE, a
    /// final no-row result, the end of the batch, the response a cursor RPC or
    /// a bulk load reads itself, `close_query`, an acknowledged ATTENTION, a
    /// cancelled streamed write); where each public call returns or its future
    /// is dropped (see [`PrimaryCall`]), which covers a response read to its end
    /// through an error, a completed withdrawal, and a command that failed or
    /// was dropped before sending its request; and between commands
    /// (`try_prepare_reset_connection`, `wait_for_mars_idle`,
    /// `try_revoke_if_idle`, `close_connection`, and before the primary's next
    /// admission). A no-op without MARS, on session clients, while the batch is
    /// open, and while the command holds its session for its own request.
    ///
    /// An ATTENTION's acknowledgement and the DONE answering a withdrawn
    /// request's `IGNORE` each end their request (`MS-TDS 2.2.1.7`).
    pub(in crate::connection) fn release_mars_primary_session_if_clean(&mut self) {
        self.release_mars_primary_session(PrimaryRelease::IfClean);
    }

    /// [`Self::release_mars_primary_session_if_clean`], or, for a call dropped
    /// mid-operation or the client being dropped, a release of a session whose
    /// batch is still open or whose command holds it.
    ///
    /// A command whose future was dropped before its response ended, or while its
    /// request was being sent, took its parser and send state with it, as did a
    /// read dropped while a result set was open. Its session is settled from
    /// transport facts alone (see `MarsConnection::settle_session`), its result
    /// state is cleared, and inside a transaction the connection is retired: the
    /// unread response may have changed the transaction.
    fn release_mars_primary_session(&mut self, how: PrimaryRelease) {
        if !self.mars_primary_admitted()
            || (how == PrimaryRelease::IfClean && self.mars_primary_session_held())
        {
            return;
        }
        let open = self.has_open_batch() || self.has_active_streamed_write();
        let dead = self.transport.connection_known_dead();
        if open && !dead && how == PrimaryRelease::IfClean {
            return;
        }
        let Some(mars) = self.mars.clone() else {
            return;
        };
        let settlement = self.smp_settlement();
        let finished = !open
            && !dead
            && matches!(
                settlement,
                SmpSettlement::Clean | SmpSettlement::Tail | SmpSettlement::Ended
            );
        if !finished {
            self.abort_mars_batch_env_if_dirty();
            if how != PrimaryRelease::ClientDropped {
                self.normalize_after_attention();
            }
            if self.mars_request_in_transaction() {
                warn!(
                    "MARS primary command interrupted inside a transaction; retiring physical connection"
                );
                mars.mark_unrecoverable();
            }
        }
        self.commit_mars_batch_env_if_dirty();
        mars.sync_negotiated_and_env(&mut self.negotiated_settings);
        self.execution_context
            .set_transaction_descriptor(mars.current_transaction_descriptor());

        let mut withdrawn = None;
        if let Some(state) = self.mars_state.as_mut() {
            if let Some(mut guard) = state.primary_reset_guard.take() {
                if state.reset_acked {
                    guard.mark_acknowledged();
                } else if settlement == SmpSettlement::Withdrawal {
                    // Handed back only once the server answers the withdrawal.
                    withdrawn = Some(guard);
                }
                // The shared reset phase owns the reset from here: re-armed for
                // whichever request is next, acknowledged, or the connection retired.
                self.reset_state = ResetAckState::Idle;
            }
            state.reset_acked = false;
            state.txn_envchange_applied = false;
        }
        let token = self
            .mars_state
            .as_mut()
            .and_then(|state| state.primary_token.take());
        if let Some(net) = self.take_network_transport_for_mars_cache() {
            mars.settle_session(net, token, withdrawn);
        }
    }

    /// Centralized `ENVCHANGE` handler used across every response-reading loop.
    pub(in crate::connection) fn apply_env_change_token(
        &mut self,
        env_change: &EnvChangeToken,
    ) -> TdsResult<()> {
        if env_change.sub_type == EnvChangeTokenSubType::ResetConnection {
            self.on_reset_connection_ack();
        }
        let Some(mars) = self.mars.clone() else {
            return self
                .execution_context
                .capture_change_property(env_change, &mut self.negotiated_settings);
        };

        match env_change.sub_type {
            EnvChangeTokenSubType::BeginTransaction
            | EnvChangeTokenSubType::CommitTransaction
            | EnvChangeTokenSubType::RollbackTransaction
            | EnvChangeTokenSubType::EnlistDtcTransaction
            | EnvChangeTokenSubType::DefectTransaction
            | EnvChangeTokenSubType::TransactionEnded => {
                let EnvChangeContainer::UInt64(u64_change) = &env_change.change_type else {
                    return Err(crate::error::Error::ProtocolError(format!(
                        "Expected UInt64 change container, but got: {env_change:?}"
                    )));
                };
                let from_tm = self.mars_state.as_ref().is_some_and(|s| s.in_tm_request);
                mars.apply_transaction_envchange(
                    env_change.sub_type,
                    *u64_change.old_value(),
                    *u64_change.new_value(),
                    from_tm,
                )?;
                if let Some(state) = self.mars_state.as_mut()
                    && !from_tm
                {
                    state.txn_envchange_applied = true;
                }
                self.execution_context
                    .set_transaction_descriptor(mars.current_transaction_descriptor());
                Ok(())
            }
            EnvChangeTokenSubType::Database
            | EnvChangeTokenSubType::Language
            | EnvChangeTokenSubType::CharacterSet
            | EnvChangeTokenSubType::SqlCollation => {
                self.execution_context
                    .capture_change_property(env_change, &mut self.negotiated_settings)?;
                if let Some(state) = self.mars_state.as_mut() {
                    if !state.batch_env.any() {
                        mars.begin_batch_env_mutation();
                    }
                    state.batch_env.mark(env_change.sub_type);
                    state.synced_env_version = None;
                }
                Ok(())
            }
            _ => self
                .execution_context
                .capture_change_property(env_change, &mut self.negotiated_settings),
        }
    }

    /// Centralized `SESSIONSTATE` handler used across every response-reading loop.
    fn apply_session_state_token(&mut self, token: &SessionStateToken) -> TdsResult<()> {
        if let Some(mars) = &self.mars {
            mars.process_session_state(token)
        } else {
            self.recovery_context.process_session_state(token)
        }
    }

    /// Attempt to reconnect a dead connection by replaying session state, under
    /// [`reconnect_with_policy`].
    #[instrument(skip(self), level = "info")]
    pub(crate) async fn reconnect(
        &mut self,
        timeout: Duration,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        use crate::error::Error;

        // Gate: session must be recoverable
        if !self
            .recovery_context
            .is_recovery_possible(&self.execution_context)
        {
            return Err(Error::SessionNotRecoverable(
                "Session state does not allow recovery".to_string(),
            ));
        }

        let Some(client_context) = self.recovery_context.client_context.as_deref() else {
            return Err(Error::SessionNotRecoverable(
                "No client context available for reconnection".to_string(),
            ));
        };

        // Snapshot session state for the reconnection LOGIN7
        let snapshot = self.recovery_context.session_state_table.snapshot(
            Some(&self.negotiated_settings.database),
            Some(&self.negotiated_settings.language),
            Some(self.negotiated_settings.database_collation),
        );

        // A replacement must not overlap the old local transport or wait for
        // graceful TLS shutdown on a socket already known to be broken.
        self.transport.abort_transport();
        let (new_transport, new_settings, new_exec_ctx, info_messages, session_state_tokens) =
            reconnect_with_policy(client_context, &snapshot, timeout, cancel_handle).await?;

        // Validate reconnection properties match original
        if let Err(validation_err) = self.recovery_context.validate_reconnection(&new_settings) {
            // Close the new transport — it's unusable
            let mut transport = new_transport;
            transport.abort_transport();
            info!("Reconnection validation failed");
            return Err(validation_err);
        }

        self.adopt_recovered_session(
            new_transport,
            new_settings,
            new_exec_ctx,
            info_messages,
            &session_state_tokens,
        )?;
        info!(
            recovery_count = self.recovery_context.recovery_count,
            "Reconnection successful"
        );
        Ok(())
    }

    /// Adopts a freshly recovered session: swaps in the new transport, settings,
    /// and execution context, then drops everything bound to the dead one.
    ///
    /// Split out of [`reconnect`](Self::reconnect) so the invariants a recovered
    /// session must satisfy can be asserted without a live server.
    fn adopt_recovered_session(
        &mut self,
        transport: AnyTransport,
        settings: NegotiatedSettings,
        execution_context: ExecutionContext,
        info_messages: Vec<SqlInfoMessage>,
        session_state_tokens: &[crate::token::tokens::SessionStateToken],
    ) -> TdsResult<()> {
        self.transport = transport;
        let database_changes = self.negotiated_settings.database_change_count;
        self.negotiated_settings = settings;
        // A recovered session is a *different* session — new login, so the
        // security context, impersonation and temp tables of the old one are
        // gone — but the settings block was built fresh and starts its count at
        // zero. Carry the old count forward and advance it, so per-database
        // caches cannot match across the reconnect. Without this the counter
        // moves backwards and an entry cached before the blip can match after
        // it, which is the one direction that is unsafe.
        self.negotiated_settings.database_change_count = database_changes.wrapping_add(1);
        self.execution_context = execution_context;

        // Reset per-request state
        self.current_metadata = None;
        self.current_data_classification = None;
        self.count_map.clear();
        self.clear_return_values();
        self.info_messages.clear();
        self.info_messages.extend(info_messages);
        // Prepared-statement handles belong to the dead session and do not
        // survive a reconnect, so drop them and their cached Always Encrypted
        // metadata.
        self.clear_session_bound_caches();
        self.current_result_set_has_been_read_till_end = false;
        self.current_result_ended_with_done_in_proc = false;
        self.active_row_read_state = ActiveRowReadState::Idle;
        self.row_already_positioned = false;
        self.parked_token = None;
        self.remaining_request_timeout = None;
        self.cancel_handle = None;

        // Read from `negotiated_settings` *after* the swap above so it is the
        // recovered session's acknowledgement, not the dead one's.
        self.recovery_context
            .adopt_reconnection(&self.negotiated_settings, session_state_tokens)?;

        // A pending reset is satisfied — more completely than RESETCONNECTION
        // would — by the fresh login: the new session is already at its login
        // defaults, and the armed header bit died with the old transport, so no
        // acknowledgement is coming. Leaving the state set would make the next
        // response report the reset as unacknowledged and discard a healthy,
        // brand-new connection.
        self.reset_state = ResetAckState::Idle;
        if let Some(trace) = self
            .recovery_context
            .client_context
            .as_ref()
            .and_then(|context| context.connection_trace.as_ref())
        {
            trace.establish(self.negotiated_settings.client_connection_id);
        }
        Ok(())
    }

    /// Clears the caches bound to a specific server session: managed
    /// prepared-statement handles, their cached Always Encrypted describe
    /// metadata, and any in-flight `sp_prepexec` capture state. Shared by the
    /// reconnect path (the old session's handles are gone) and the
    /// connection-reset path (`sp_reset_connection` drops server-side prepared
    /// handles), so a later `execute_prepared` re-prepares against the live
    /// session instead of aliasing a stale or unrelated handle.
    fn clear_session_bound_caches(&mut self) {
        self.prepared_handles.clear();
        self.prepared_param_encryption.clear();
        self.pending_capture = None;
        self.pending_prepared_param_encryption = None;
        if let Some(mars) = &self.mars {
            mars.clear_prepared_handles();
        }
    }

    /// Confirms a reset and reconciles client state with the reset server session.
    ///
    /// `prepare_reset_connection` performs the same invalidation at arm time so
    /// the carrying request cannot use stale state. Repeating it here is
    /// intentional: this is the protocol-level transition shared by every token
    /// processing path, including resets not coordinated by the ODBC checkout
    /// flow.
    fn on_reset_connection_ack(&mut self) {
        self.reset_state = ResetAckState::Idle;
        if let Some(state) = self.mars_state.as_mut() {
            state.reset_acked = true;
            state.batch_env = EnvFields::default();
        }
        if let Some(mars) = &self.mars {
            mars.on_reset_connection_ack();
            let synced = mars.sync_env_into_settings(&mut self.negotiated_settings);
            if let Some(state) = self.mars_state.as_mut() {
                state.synced_env_version = Some(synced);
                // Siblings wait for the reset only until the server acknowledges it,
                // not until the primary's batch is drained.
                if let Some(mut guard) = state.primary_reset_guard.take() {
                    guard.mark_acknowledged();
                }
            }
        } else {
            self.recovery_context.session_state_table.reset();
            self.clear_session_bound_caches();
            self.negotiated_settings.restore_login_defaults();
        }
    }

    /// Advances reset-acknowledgement tracking for one token just read from a
    /// response, and fails the connection when the acknowledgement is provably
    /// missing.
    ///
    /// The packet writer — not this client — consumes the armed mode, so the
    /// only way to learn that the bit truly reached the wire is to ask the
    /// writer. That is done solely while this client still believes a reset is
    /// armed, so a dispatch record left behind by a response that was never
    /// read cannot be charged to an unrelated later request.
    ///
    /// SQL Server resets the session *before* it parses the carrying request,
    /// so the `ResetConnection` ENVCHANGE precedes everything that request
    /// produces. The first token that is evidence the request actually ran is
    /// therefore the last moment the acknowledgement could still have arrived,
    /// and its absence means the session was never reset. ERROR is exempt so a
    /// server diagnostic reaches the caller instead of being masked by this
    /// one; a reset still unacknowledged after it is caught on the next token.
    fn observe_response_token(&mut self, token: &Tokens) -> TdsResult<()> {
        if matches!(self.reset_state, ResetAckState::Armed(_))
            && self.transport.as_writer().take_reset_dispatched()
        {
            self.reset_state = ResetAckState::AwaitingAck;
        }

        if self.reset_state != ResetAckState::AwaitingAck || !Self::proves_request_ran(token) {
            return Ok(());
        }

        warn!(
            token = Self::token_variant_name(token),
            "Request carrying the RESETCONNECTION bit produced output without a ResetConnection \
             ENVCHANGE; marking connection dead"
        );
        // Clearing first keeps the failure to a single report: the caller's
        // error drain reads more tokens on the same dead connection.
        self.reset_state = ResetAckState::Idle;
        self.transport.mark_known_dead();
        if let Some(mars) = &self.mars {
            mars.mark_unrecoverable();
        }
        Err(crate::error::Error::ConnectionResetNotAcknowledged)
    }

    /// The token's variant name, for diagnostics. Deliberately *not* `?token`:
    /// the tokens that reach the failure log are typically ROW or RETURNVALUE,
    /// whose Debug output is customer row and output-parameter data. The kind is
    /// the whole diagnostic value here; the payload is not ours to log.
    ///
    /// Kept as an explicit match rather than `?token.token_type()` because that
    /// collapses `Done` / `DoneInProc` / `DoneProc` into a single
    /// `TokenType::Done`, and which of the three ended the carrying request is
    /// exactly the detail worth having when diagnosing an unacknowledged reset.
    /// The match is exhaustive, so a new variant is a build break, not a silent
    /// gap.
    fn token_variant_name(token: &Tokens) -> &'static str {
        match token {
            Tokens::Done(_) => "Done",
            Tokens::DoneInProc(_) => "DoneInProc",
            Tokens::DoneProc(_) => "DoneProc",
            Tokens::EnvChange(_) => "EnvChange",
            Tokens::Error(_) => "Error",
            Tokens::Info(_) => "Info",
            Tokens::LoginAck(_) => "LoginAck",
            Tokens::FeatureExtAck(_) => "FeatureExtAck",
            Tokens::FedAuthInfo(_) => "FedAuthInfo",
            Tokens::SessionState(_) => "SessionState",
            Tokens::Sspi(_) => "Sspi",
            Tokens::Row(_) => "Row",
            Tokens::ColMetadata(_) => "ColMetadata",
            Tokens::DataClassification(_) => "DataClassification",
            Tokens::Order(_) => "Order",
            Tokens::ReturnStatus(_) => "ReturnStatus",
            Tokens::ReturnValue(_) => "ReturnValue",
            Tokens::TabName => "TabName",
            Tokens::ColInfo => "ColInfo",
        }
    }

    /// Whether a token proves the server started executing the request, and so
    /// is past the point where a `ResetConnection` ENVCHANGE could still
    /// arrive. ENVCHANGE, INFO, and SESSIONSTATE can legitimately precede or
    /// accompany the acknowledgement; ERROR is treated as inconclusive so the
    /// server's own diagnostic wins. DONE_ATTN acknowledges the cancellation,
    /// not execution of the request that carried RESETCONNECTION.
    fn proves_request_ran(token: &Tokens) -> bool {
        match token {
            Tokens::EnvChange(_) | Tokens::Info(_) | Tokens::SessionState(_) | Tokens::Error(_) => {
                false
            }
            Tokens::Done(done) | Tokens::DoneInProc(done) | Tokens::DoneProc(done)
                if done.status.contains(DoneStatus::ATTN) =>
            {
                false
            }
            _ => true,
        }
    }

    /// Settles reset tracking left over from an earlier request whose response
    /// was abandoned before any verdict could be reached.
    ///
    /// Cancellation and timeout are the reachable cases. Their ATTENTION drain
    /// replays a retained `ResetConnection` ENVCHANGE when one arrived. If the
    /// drain reaches DONE_ATTN without any token proving the carrying request
    /// ran, acknowledgement tracking remains outstanding for this boundary to
    /// settle.
    ///
    /// This runs at the request boundary, before the current request has sent
    /// anything, so a dispatch record or outstanding acknowledgement seen here
    /// necessarily belongs to an earlier request. Carrying that suspicion
    /// forward would mark a healthy connection dead on the first token of a
    /// request that never had anything to do with the reset — the failure mode
    /// this verification exists to avoid causing.
    ///
    /// Called from both [`begin_command`](Self::begin_command) and
    /// [`check_and_reconnect`](Self::check_and_reconnect) because neither alone
    /// is universal: the cursor RPCs in `cursor_ops` never call `begin_command`,
    /// and the transaction ops deliberately skip recovery. Together they cover
    /// every request path. It is idempotent — once settled, the state is `Idle`
    /// and the dispatch record consumed — so reaching it twice is harmless.
    ///
    /// Settling as reset rather than as a failure is what the protocol
    /// supports: the server resets the session *before* it processes the
    /// carrying request, the bit demonstrably reached the wire, and
    /// `prepare_reset_connection` already reconciled every client-side cache at
    /// arm time. No pool guarantee is weakened either — an abandoned carrier
    /// fails its own request, so the checkout that issued it reports failure and
    /// discards the connection.
    ///
    /// This is also where a *lost* arm is recovered. `PacketWriter::new`
    /// consumes the armed mode before any bytes are written, so a message
    /// abandoned during serialization (e.g. a parameter-encoding or Always
    /// Encrypted failure, which propagates without condemning the transport)
    /// takes the arm with it while leaving no dispatch record. Left alone the
    /// connection would sit in `Armed` forever: no request would carry the bit,
    /// so nothing could ever reach `AwaitingAck`, and the session would never be
    /// reset with nothing to notice. Re-arming the carried mode restores the
    /// invariant that `Armed` means "the next eligible request carries it".
    fn settle_abandoned_reset_verification(&mut self) {
        let carried = self.transport.as_writer().take_reset_dispatched();
        let abandoned = match self.reset_state {
            ResetAckState::Idle => false,
            // Still `Armed` with the bit already sent: an earlier request
            // carried it and its response was abandoned before the first token.
            ResetAckState::Armed(mode) => {
                if !carried {
                    // The arm may have been consumed by a message that never
                    // reached the wire. Re-arming is safe either way: if the
                    // writer still holds it, this overwrites it with the same
                    // mode; if it was lost, this puts it back.
                    self.transport.as_writer().set_reset_mode(mode);
                    return;
                }
                true
            }
            // The response ended without ever reaching a verdict token.
            ResetAckState::AwaitingAck => true,
        };
        if !abandoned {
            return;
        }
        warn!(
            "A request carrying the RESETCONNECTION bit was abandoned before its acknowledgement \
             could be observed; treating the session as reset rather than charging the next request"
        );
        self.reset_state = ResetAckState::Idle;
    }

    /// True when a RESETCONNECTION bit has been armed but the server has not yet
    /// acknowledged it with a `ResetConnection` ENVCHANGE.
    ///
    /// The client verifies this itself: the response to the request that carried
    /// the bit must contain the ENVCHANGE, or the connection is marked dead and
    /// the request fails with
    /// [`Error::ConnectionResetNotAcknowledged`](crate::error::Error::ConnectionResetNotAcknowledged).
    /// This is exposed for observability and for a pool that wants to assert the
    /// reset has been settled; correctness does not depend on anyone calling it.
    pub fn reset_pending(&self) -> bool {
        if let Some(mars) = &self.mars {
            mars.reset_pending() || self.reset_state != ResetAckState::Idle
        } else {
            self.reset_state != ResetAckState::Idle
        }
    }

    /// Converts a server `ERROR` token into [`SqlErrorInfo`], marking the
    /// transport known-dead when the error is fatal (severity/class ≥
    /// [`FATAL_ERROR_SEVERITY`]). A fatal error breaks the session even when the
    /// socket is still readable, so flagging it here lets a later pool checkout
    /// discard the connection instead of handing back an unusable one.
    fn record_error_token(
        &mut self,
        error_token: &crate::token::tokens::ErrorToken,
    ) -> SqlErrorInfo {
        if error_token.severity >= FATAL_ERROR_SEVERITY {
            warn!(
                severity = error_token.severity,
                number = error_token.number,
                "Fatal server error token received; marking connection dead"
            );
            self.transport.mark_known_dead();
            if let Some(mars) = &self.mars {
                mars.mark_unrecoverable();
            }
        }
        let mut error = SqlErrorInfo::from(error_token);
        error.diagnostic_ordinal = self.next_diagnostic_ordinal;
        self.next_diagnostic_ordinal = self.next_diagnostic_ordinal.saturating_add(1);
        if let Some(batch) = self.prepared_batch.as_mut()
            && let Some(row) = batch.current.as_mut()
        {
            error.parameter_set = Some(row.row_index);
            row.errors.push(error.clone());
        }
        error
    }

    /// Returns the database collation active for this client.
    ///
    /// If the collation changed after login (via an ENVCHANGE token), the
    /// updated value is returned; otherwise the collation negotiated at login.
    /// On a MARS connection, a session client (`MarsSessionLease` or an attached
    /// `TdsRequest`) and an admitted primary return their own batch-local
    /// collation (matching [`database`](Self::database),
    /// [`language`](Self::language), and [`char_set`](Self::char_set)), while an
    /// idle primary returns the connection's published collation.
    pub fn get_collation(&self) -> SqlCollation {
        if let Some(mars) = &self.mars
            && self.mars_primary_idle()
        {
            mars.with_env(|env| env.database_collation)
        } else {
            self.negotiated_settings.database_collation
        }
    }

    /// Returns the name of the database this client's commands run in.
    ///
    /// Reflects any change made after login (e.g. a `USE` statement, surfaced
    /// via an ENVCHANGE token); otherwise the database negotiated at login. On a
    /// MARS connection this is this client's own copy, synced when it is
    /// admitted, when its response ends and on reset; the connection's is
    /// [`current_database`](Self::current_database).
    ///
    /// Intended for connection-pool consumers that need to match a pooled
    /// connection to a request or decide whether a reset is required.
    pub fn database(&self) -> &str {
        &self.negotiated_settings.database
    }

    /// How many database-change events this session has seen: every
    /// `ENV_DATABASE` the server reported, plus every restore to login defaults
    /// on a connection reset, plus every transparent reconnect — a recovered
    /// session is a different session, so a per-database cache must not match
    /// across one.
    ///
    /// **Compare for equality, do not treat as a watermark.** The count is
    /// carried across a reconnect and advanced, so it does not decrease today,
    /// but it is a change token rather than a monotonic clock and wraps on
    /// overflow; only "same value" carries meaning.
    ///
    /// Pair this with [`database()`](Self::database) when caching per-database
    /// state. The name alone misses a `USE [X]` issued while already in `X`,
    /// which still produces an `ENVCHANGE` and, combined with an `EXECUTE AS`,
    /// is the only indication the database principal may have changed.
    /// msodbcsql flags its own `USER_NAME()` refresh on any `ENV_DATABASE`
    /// token without comparing names (`sqlctokn.cpp:2866-2882`).
    pub fn database_change_count(&self) -> u64 {
        if let Some(mars) = &self.mars {
            mars.with_env(|env| env.database_change_count)
        } else {
            self.negotiated_settings.database_change_count
        }
    }

    /// Returns the language this client's commands run with.
    ///
    /// Reflects any change made after login (e.g. `SET LANGUAGE`, surfaced via
    /// an ENVCHANGE token); otherwise the language negotiated at login. On a
    /// MARS connection this is this client's own copy, as for
    /// [`database`](Self::database); the connection's is
    /// [`current_language`](Self::current_language).
    ///
    /// Intended for connection-pool consumers that need to match a pooled
    /// connection to a request or decide whether a reset is required.
    pub fn language(&self) -> &str {
        &self.negotiated_settings.language
    }

    /// Returns the login settings for an independent connection to the same
    /// server and current database, for work that must not disturb this
    /// session's pending results. Connection retry is disabled on the copy:
    /// such a connection is short-lived and has no session state to recover.
    /// The copy does not share this session's connection trace, whose client
    /// connection ID must keep naming this session.
    ///
    /// `None` when the client was built without its login context.
    pub fn secondary_client_context(&self) -> Option<ClientContext> {
        let mut context = self.login_context()?.clone();
        context.database = self.current_database().into_owned();
        context.connect_retry_count = 0;
        context.connection_trace = None;
        Some(context)
    }

    /// Network policy captured before this connection's first transport attempt.
    pub fn multi_subnet_failover_policy(
        &self,
    ) -> Option<super::multi_subnet_failover::MultiSubnetFailoverPolicy> {
        self.login_context()?.multi_subnet_failover_policy()
    }

    /// Returns the negotiated TDS packet size, in bytes.
    ///
    /// The packet size is fixed for the lifetime of the connection (the server
    /// rejects mid-session packet-size changes), so this always reflects the
    /// value negotiated at login.
    pub fn packet_size(&self) -> u32 {
        if let Some(mars) = &self.mars {
            mars.with_negotiated(|ns| ns.session_settings.packet_size)
        } else {
            self.negotiated_settings.session_settings.packet_size
        }
    }

    /// Returns whether application traffic remains encrypted after login.
    pub fn is_encrypted(&self) -> bool {
        if let Some(mars) = &self.mars {
            mars.is_encrypted()
        } else {
            matches!(
                self.transport.as_writer_ref().get_encryption_setting(),
                NegotiatedEncryptionSetting::Mandatory | NegotiatedEncryptionSetting::Strict
            )
        }
    }

    /// Returns the SQL Server version reported in the `LOGINACK` token, if the
    /// server sent one during login.
    pub fn server_version(&self) -> Option<crate::core::Version> {
        if let Some(mars) = &self.mars {
            mars.with_negotiated(|ns| ns.login_ack_server_version)
        } else {
            self.negotiated_settings.login_ack_server_version
        }
    }

    /// Returns the instance name the server reported for itself during login
    /// (`@@SERVERNAME`), which is not necessarily the host the client dialled.
    pub fn server_reported_name(&self) -> Option<&str> {
        self.negotiated_settings.server_reported_name.as_deref()
    }

    /// The GUID sent in PRELOGIN for the current physical connection.
    /// Changes after transparent recovery, but not after a pool reset.
    pub fn client_connection_id(&self) -> uuid::Uuid {
        if let Some(mars) = &self.mars {
            mars.with_negotiated(|ns| ns.client_connection_id)
        } else {
            self.negotiated_settings.client_connection_id
        }
    }

    /// Returns the character-set name from the latest `CHARACTER_SET`
    /// `ENVCHANGE`, which a reset restores to the login's. Modern servers report
    /// a `SQL_COLLATION` change instead and send no character-set name, so this
    /// is commonly `None`. On a MARS connection this is this client's own copy,
    /// as for [`database`](Self::database); the connection's is
    /// [`current_char_set`](Self::current_char_set).
    pub fn char_set(&self) -> Option<&str> {
        self.negotiated_settings.char_set.as_deref()
    }

    /// The Windows code page the current database collation selects, as
    /// msodbcsql derives it for `SQL_COLLATION_SEQ` (`CodePageFromTDSCollation`).
    pub fn collation_code_page(&self) -> Option<u16> {
        self.get_collation().code_page()
    }

    /// Returns `true` if the connection is known to be dead.
    ///
    /// This surfaces the connection's last-known liveness status, updated
    /// whenever the connection is explicitly closed or an I/O operation observes
    /// it broken. It is a cached read: it never touches the socket, so it is
    /// always safe to call regardless of connection state and never consumes
    /// in-flight protocol data.
    ///
    /// A `true` result means the connection is definitively dead. A `false`
    /// result means it has not been observed dead — it may still have failed
    /// silently while idle. That case is handled transparently by idle
    /// connection resiliency, which detects and recovers a dead connection on
    /// the next operation. This makes the method suitable for connection pools
    /// that want a cheap, always-safe liveness check before handing out a
    /// connection.
    pub fn is_connection_dead(&self) -> bool {
        if let Some(mars) = &self.mars {
            mars.is_dead() || self.transport.connection_known_dead()
        } else {
            self.transport.connection_known_dead()
        }
    }

    /// Marks the connection known-dead so [`is_connection_dead`] reports it
    /// without touching the socket. A caller that observes the session in an
    /// unrecoverable state — e.g. a connection-pool reset that failed partway —
    /// uses this so a later liveness check discards the connection instead of
    /// handing back a session left in an unknown state.
    ///
    /// [`is_connection_dead`]: Self::is_connection_dead
    pub fn mark_connection_dead(&mut self) {
        self.transport.mark_known_dead();
        if let Some(mars) = &self.mars {
            mars.mark_unrecoverable();
        }
    }

    /// How many requests have passed the pre-send connection check, which
    /// recovers a dead connection or rejects the request before any of it is
    /// written. Statement requests (SQL batches, RPCs including cursor RPCs, and
    /// bulk loads) and transaction begins run that check; other
    /// transaction-manager requests skip it and are not counted. A statement
    /// request that fails with this count unchanged sent nothing, so a caller
    /// can keep state the request would otherwise have replaced.
    pub fn requests_admitted(&self) -> u64 {
        self.requests_admitted
    }

    /// Whether the last transaction request sent through this client began a
    /// transaction, even if it then failed: a BEGIN whose transaction ENVCHANGE
    /// arrived before its timeout began one. On a MARS connection another
    /// session can also begin one, so after a failed BEGIN
    /// [`has_active_transaction`](Self::has_active_transaction) cannot tell a
    /// caller undoing it whose transaction is active; this can, as it is judged
    /// while the request still holds the lock that serializes transaction
    /// requests. Every `&mut self` transaction call clears it first, one refused
    /// before sending included; the `&self` `*_transaction_shared` calls leave
    /// it unchanged.
    pub fn last_transaction_request_began(&self) -> bool {
        self.last_transaction_request_began
    }

    pub(crate) fn get_current_metadata(&self) -> Option<&ColMetadataToken> {
        self.current_metadata.as_deref()
    }

    /// Data Classification version the server enabled at login, or `None` when
    /// it was not requested or the server declined it. Result sets carry
    /// classification only when this is `Some`.
    #[inline]
    pub fn negotiated_data_classification_version(&self) -> Option<DataClassificationVersion> {
        if let Some(mars) = &self.mars {
            mars.with_negotiated(|ns| ns.session_settings.data_classification_version())
        } else {
            self.negotiated_settings
                .session_settings
                .data_classification_version()
        }
    }

    /// Native JSON version enabled for the current physical session.
    /// `None` means the server omitted the acknowledgement or returned version
    /// zero. Routing and session recovery replace this with the new login's value.
    pub fn negotiated_json_version(&self) -> Option<u8> {
        if let Some(mars) = &self.mars {
            mars.with_negotiated(|ns| ns.session_settings.json_version())
        } else {
            self.negotiated_settings.session_settings.json_version()
        }
    }

    /// Moves the current result set's description out, for a request whose
    /// session client is handed back.
    pub(crate) fn take_result_set_description(&mut self) -> Option<ResultSetDescription> {
        let classification = self.current_data_classification.take();
        self.current_metadata
            .take()
            .map(|metadata| ResultSetDescription {
                metadata,
                classification,
            })
    }

    /// VECTOR version enabled for the current physical session, or zero when
    /// the server did not acknowledge it. Recovery replaces the negotiated value.
    pub fn negotiated_vector_version(&self) -> u8 {
        if let Some(mars) = &self.mars {
            mars.with_negotiated(|ns| ns.vector_version())
        } else {
            self.negotiated_settings.vector_version()
        }
    }

    /// Rows affected by the most recently executed statement.
    ///
    /// Returns the row count from the last DONE token that carried the
    /// `DONE_COUNT` flag **and** was not tagged with the `SQLSELECT` command,
    /// or `-1` when no such count is available (DDL, `SET NOCOUNT ON`, a
    /// forward-only SELECT whose trailing DONE has not been read, a statement
    /// error returned under [`BatchErrorMode::Continue`], or before any
    /// statement has executed). This maps directly to the value ODBC
    /// `SQLRowCount` reports.
    ///
    /// The `SQLSELECT` exclusion exists because SQL Server sets `DONE_COUNT` on
    /// variable assignment (`DECLARE @x int = 1`, `SET @x = 1`,
    /// `SELECT @x = col FROM t`) while tagging it `SQLSELECT`; that count is not
    /// an update count and neither msodbcsql nor .NET SqlClient reports it. See
    /// the comment in `advance_to_result_boundary`.
    pub fn last_rows_affected(&self) -> i64 {
        self.last_rows_affected
    }

    /// Drains the per-statement affected-row counts captured since the last
    /// COLMETADATA (or command start), in statement order. Used by the ODBC
    /// layer to surface each DML statement in a pure-DML batch as its own
    /// result set. `SQLSELECT`-tagged counts are excluded, as for
    /// [`last_rows_affected`](Self::last_rows_affected). Returns an empty vec
    /// when the batch produced no qualifying counted DONE (e.g. DDL,
    /// `SET NOCOUNT ON`, or only variable assignments).
    pub fn take_dml_result_counts(&mut self) -> Vec<i64> {
        std::mem::take(&mut self.dml_result_counts)
    }

    /// Updates the remaining timeout by subtracting the elapsed time.
    fn update_remaining_timeout(&mut self, start: Instant) {
        self.remaining_request_timeout = self.remaining_request_timeout.map(|t| {
            let elapsed = start.elapsed();
            if elapsed > t {
                Duration::ZERO
            } else {
                t.saturating_sub(elapsed)
            }
        });
    }

    #[inline]
    /// Starts timeout accounting only when the request has a finite budget.
    fn request_timeout_start(&self) -> Option<Instant> {
        self.remaining_request_timeout.map(|_| Instant::now())
    }

    /// Pre-execution check: detect a dead connection and attempt session recovery.
    ///
    /// Call this at the top of any operation that sends a TDS request (SQL
    /// batch, RPC, bulk load, `BEGIN TRANSACTION`). Recovery is attempted only
    /// when all of the following hold; otherwise this is a cheap no-op that
    /// returns `Duration::ZERO`:
    /// - session recovery was negotiated at login, and the server offered a
    ///   retry count (`connect_retry_count > 0`); and
    /// - the underlying socket is actually dead (a non-blocking poll).
    ///
    /// `timeout_sec` is the overall budget for recovery **and** the subsequent
    /// execution, matching ODBC's `CheckOrRecoverConnection` (which deducts
    /// recovery time from the remaining command timeout). Charge the returned
    /// duration back with [`deduct_timeout`](Self::deduct_timeout) so recovery
    /// and execution share the budget at whole-second precision.
    /// When `timeout_sec` is `None` or `Some(0)`,
    /// recovery is instead bounded by the login `connect_timeout`, so it can
    /// never block indefinitely.
    ///
    /// Operations inside an active transaction (`COMMIT`, `ROLLBACK`, `SAVE`)
    /// intentionally skip recovery — `is_recovery_possible()` returns `false`
    /// while a transaction is open, matching SqlClient's
    /// `RestoreBrokenConnection` behavior.
    ///
    /// A caller managing prepared statements uses this as its single recovery
    /// point: a successful reconnect clears the client's prepared-handle map, so
    /// the next [`execute_prepared`](Self::execute_prepared) re-prepares against
    /// the new session instead of addressing a plan that died with the old one.
    ///
    /// # Parameters
    /// - `timeout_sec`: recovery budget in seconds; `None` (or `Some(0)`) falls
    ///   back to the connection's `connect_timeout`.
    /// - `cancel_handle`: optional token used to abort an in-progress reconnect.
    ///
    /// # Returns
    /// The wall-clock time spent reconnecting, or `Duration::ZERO` when no
    /// reconnect was needed.
    ///
    /// # Errors
    /// Returns [`Error::ConnectionClosed`](crate::error::Error::ConnectionClosed)
    /// when the socket is dead but the session state forbids recovery (e.g. an
    /// open transaction), and propagates any error raised by the underlying
    /// `reconnect()` attempt (including a timed-out or cancelled reconnect).
    pub(crate) async fn check_and_reconnect(
        &mut self,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Duration> {
        self.check_connection(timeout_sec, cancel_handle, true, None)
            .await
    }

    fn bulk_copy_time_remaining(deadline: Option<Instant>) -> TdsResult<Option<Duration>> {
        let Some(deadline) = deadline else {
            return Ok(None);
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now().into_std());
        if remaining.is_zero() {
            return Err(crate::error::Error::TimeoutError(
                crate::error::TimeoutErrorType::String("operation timeout exhausted".to_string()),
            ));
        }
        Ok(Some(remaining))
    }

    async fn check_connection(
        &mut self,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
        allow_recovery: bool,
        operation_deadline: Option<Instant>,
    ) -> TdsResult<Duration> {
        Self::bulk_copy_time_remaining(operation_deadline)?;
        // Request boundary. `begin_command` misses the cursor RPCs (they never
        // call it) and this misses the transaction ops (they deliberately skip
        // recovery), so the settle lives in both; it is idempotent, so a path
        // that reaches it twice costs nothing.
        self.settle_abandoned_reset_verification();
        // Same reasoning: a cursor RPC after a `Continue` batch must not inherit
        // that batch's error mode or prior command's MARS transaction flag.
        self.reset_statement_walk_state();
        self.reset_mars_command_state();

        #[cfg(test)]
        if let Some(elapsed) = self.reconnect_elapsed_for_test.take() {
            return Ok(self.admit(elapsed));
        }

        // MARS path: child sessions are already admitted by `TdsRequest::prepare_for_command`;
        // primary MARS `TdsClient` admits lazily and checks out a cached SMP session.
        if let Some(mars) = self.mars.clone() {
            let is_child = self.mars_state.as_ref().is_some_and(|s| s.is_child_session);
            if is_child {
                if mars.is_dead() || self.transport.connection_known_dead() {
                    return Err(crate::error::Error::ConnectionClosed(
                        "MARS session or connection is closed or broken".to_string(),
                    ));
                }
                let admission = self.mars_state.as_mut().map_or(Duration::ZERO, |state| {
                    std::mem::take(&mut state.admission_elapsed)
                });
                if allow_recovery && self.mars_child_should_resync(&mars) {
                    return self
                        .mars_prepare_child_with_resync(
                            mars,
                            admission,
                            timeout_sec,
                            operation_deadline,
                            cancel_handle,
                        )
                        .await;
                }
                mars.sync_env_into_client(self);
                self.execution_context
                    .set_transaction_descriptor(mars.current_transaction_descriptor());
                return Ok(self.admit(admission));
            }

            return Box::pin(self.mars_admit_primary(
                mars,
                allow_recovery,
                timeout_sec,
                operation_deadline,
                cancel_handle,
            ))
            .await;
        }

        let connect_retry_count = self
            .recovery_context
            .client_context
            .as_ref()
            .map_or(0, |ctx| ctx.connect_retry_count);

        // A cached dead verdict is authoritative. Without this gate, callers
        // with recovery disabled (including intentionally closed clients and
        // clients retired after protocol desynchronization) would fall through
        // and write another request to the unusable transport.
        let recovery_enabled = allow_recovery && self.recovery_context.session_recovery_negotiated;
        let known_dead = self.transport.connection_known_dead();
        if known_dead && (!recovery_enabled || connect_retry_count == 0) {
            return Err(crate::error::Error::ConnectionClosed(
                "Connection is dead and session recovery is unavailable".to_string(),
            ));
        }

        // Only attempt recovery when session recovery was negotiated and
        // the server supports retry (connect_retry_count > 0).
        if !recovery_enabled {
            return Ok(self.admit(Duration::ZERO));
        }
        if connect_retry_count == 0 {
            return Ok(self.admit(Duration::ZERO));
        }

        // Non-blocking poll — returns immediately. Skipped once the verdict is
        // already in: a session retired by a fatal ERROR token or a failed drain
        // stays unusable however healthy its socket still looks.
        if !known_dead && !self.transport.is_connection_dead() {
            return Ok(self.admit(Duration::ZERO));
        }

        // Connection is dead. Check if recovery is possible.
        if !self
            .recovery_context
            .is_recovery_possible(&self.execution_context)
        {
            return Err(crate::error::Error::ConnectionClosed(
                "Connection is dead and session state does not allow recovery".to_string(),
            ));
        }

        // Allocate only after detecting a dead connection, keeping recovery
        // timing and login state out of the ordinary command future.
        Box::pin(self.reconnect_for_command(timeout_sec, cancel_handle, operation_deadline)).await
    }

    /// Whether a retained MARS child session entering `check_connection` should
    /// run the cold `ENV_RESYNC_QUERY` path. Kept synchronous so its locals do
    /// not enlarge `check_connection`'s async state machine.
    fn mars_child_should_resync(&mut self, mars: &MarsConnection) -> bool {
        let Some(state) = self.mars_state.as_mut() else {
            return false;
        };
        let skip_at = state.skip_resync_at_env_version.take();
        if state.in_request_command || state.in_tm_request {
            return false;
        }
        mars.with_env(|env| env.env_state_uncertain && skip_at != Some(env.database_change_count))
    }

    /// Cold path for a retained MARS child session (`MarsSessionLease` or
    /// `acquire_session_mut`) starting a new command while the shared
    /// environment is uncertain: re-syncs when alone under the remaining command
    /// deadline, then syncs the shared environment and transaction descriptor.
    fn mars_prepare_child_with_resync<'a>(
        &'a mut self,
        mars: Arc<MarsConnection>,
        admission: Duration,
        timeout_sec: Option<u32>,
        operation_deadline: Option<Instant>,
        cancel_handle: Option<&'a CancelHandle>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = TdsResult<Duration>> + Send + 'a>> {
        Box::pin(async move {
            let started = Instant::now();
            let command_deadline =
                crate::connection::mars::command_deadline(timeout_sec).map(|d| {
                    d.checked_sub(admission)
                        .unwrap_or_else(tokio::time::Instant::now)
                });
            let deadline = crate::connection::mars::earliest_deadline(
                command_deadline,
                operation_deadline.map(tokio::time::Instant::from_std),
            );
            let _ = mars
                .resync_uncertain_env_if_needed(None, deadline, cancel_handle)
                .await?;
            let resync_elapsed = started.elapsed();
            mars.sync_env_into_client(self);
            self.execution_context
                .set_transaction_descriptor(mars.current_transaction_descriptor());
            Ok(self.admit(admission.saturating_add(resync_elapsed)))
        })
    }

    /// Admits the primary's command, bounding the admission, a recovery it runs
    /// and the environment resync by one deadline: the earlier of the command's
    /// timeout and the operation's (a bulk copy started with
    /// [`BulkCopy::start_timeout_at`](crate::connection::bulk_copy::BulkCopy::start_timeout_at)).
    async fn mars_admit_primary(
        &mut self,
        mars: Arc<MarsConnection>,
        allow_recovery: bool,
        timeout_sec: Option<u32>,
        operation_deadline: Option<Instant>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Duration> {
        self.release_mars_primary_session_if_clean();
        let started = Instant::now();
        let deadline = crate::connection::mars::earliest_deadline(
            crate::connection::mars::command_deadline(timeout_sec),
            operation_deadline.map(tokio::time::Instant::from_std),
        );
        let admitted = mars
            .admit_request_until(None, allow_recovery, deadline, cancel_handle)
            .await?;

        if mars.is_env_state_uncertain() {
            let _ = mars
                .resync_uncertain_env_if_needed(
                    Some(admitted.token.interval()),
                    deadline,
                    cancel_handle,
                )
                .await?;
        }
        let elapsed = started.elapsed();

        let net = mars.checkout_session()?;
        self.transport = AnyTransport::network(net);
        mars.sync_negotiated_and_env(&mut self.negotiated_settings);
        self.execution_context
            .set_transaction_descriptor(mars.current_transaction_descriptor());

        if let Some(state) = self.mars_state.as_mut() {
            state.request_interval = Some(admitted.token.interval());
            state.primary_token = Some(admitted.token);
            state.reset_acked = false;
            if let Some(guard) = admitted.reset_guard {
                let mode = guard.mode();
                let hook = guard.dispatched_hook();
                state.primary_reset_guard = Some(guard);
                self.arm_mars_reset_carrier(mode, hook);
            }
        }
        Ok(self.admit(elapsed))
    }

    async fn reconnect_for_command(
        &mut self,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
        operation_deadline: Option<Instant>,
    ) -> TdsResult<Duration> {
        // Use the command timeout as the reconnection budget. If no command
        // timeout is set, fall back to connect_timeout so reconnection is
        // still bounded.
        let reconnect_timeout = match timeout_sec {
            Some(t) if t > 0 => Duration::from_secs(t as u64),
            _ => {
                let connect_timeout = self
                    .recovery_context
                    .client_context
                    .as_ref()
                    .map_or(15, |ctx| ctx.connect_timeout);
                Duration::from_secs(connect_timeout as u64)
            }
        };
        let reconnect_timeout = Self::bulk_copy_time_remaining(operation_deadline)?
            .map_or(reconnect_timeout, |remaining| {
                reconnect_timeout.min(remaining)
            });

        let start = Instant::now();
        self.reconnect(reconnect_timeout, cancel_handle).await?;
        Ok(self.admit(start.elapsed()))
    }

    /// Counts a request [`check_and_reconnect`](Self::check_and_reconnect)
    /// lets through; see [`requests_admitted`](Self::requests_admitted).
    fn admit(&mut self, elapsed: Duration) -> Duration {
        self.requests_admitted = self.requests_admitted.wrapping_add(1);
        elapsed
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn check_and_reconnect_for_test(
        &mut self,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Duration> {
        let mut call = self.primary_call()?;
        let result = call.check_and_reconnect(timeout_sec, cancel_handle).await;
        call.complete(result)
    }

    /// Charges whole elapsed seconds against a command-timeout budget.
    ///
    /// # Parameters
    /// - `timeout_sec`: remaining command budget in seconds; `None` means "no
    ///   timeout".
    /// - `elapsed`: time already consumed.
    ///
    /// `None` and caller-supplied `Some(0)` both represent an infinite budget.
    /// A positive timeout becomes [`CommandTimeoutBudget::Exhausted`] when
    /// elapsed time consumes it, which must be rejected by `into_timeout` before a
    /// request is serialized.
    /// Truncate elapsed time so sub-second cleanup cannot exhaust a one-second
    /// budget. Multi-step callers must pass the original budget and cumulative
    /// elapsed time, limiting rounding slack to less than one second.
    pub(in crate::connection) fn deduct_timeout(
        timeout_sec: Option<u32>,
        elapsed: Duration,
    ) -> CommandTimeoutBudget {
        let Some(timeout_sec) = timeout_sec.and_then(NonZeroU32::new) else {
            return CommandTimeoutBudget::None;
        };
        let elapsed_secs = u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX);

        match NonZeroU32::new(timeout_sec.get().saturating_sub(elapsed_secs)) {
            Some(remaining) => CommandTimeoutBudget::Remaining(remaining),
            None => CommandTimeoutBudget::Exhausted,
        }
    }
}

impl ResultSet for TdsClient {
    fn get_metadata(&self) -> &Vec<ColumnMetadata> {
        // If no metadata is available, return an empty vector
        // This can happen if get_metadata is called before executing a query
        // or if the query didn't return any result sets
        self.current_metadata
            .as_ref()
            .map(|m| &m.columns)
            .unwrap_or(&self.empty_metadata)
    }

    fn data_classification(&self) -> Option<&DataClassificationMetadata> {
        let entry = self.current_data_classification.as_deref()?;
        let current = self.current_metadata.as_ref()?;
        Arc::ptr_eq(current, &entry.metadata).then_some(&entry.classification)
    }

    fn next_row(&mut self) -> impl Future<Output = TdsResult<Option<Vec<ColumnValues>>>> + Send {
        self.get_next_row()
    }

    fn next_row_into(
        &mut self,
        writer: &mut (dyn RowWriter + Send),
    ) -> impl Future<Output = TdsResult<bool>> + Send {
        TdsClient::next_row_into(self, writer)
    }

    fn maybe_has_unread_rows(&self) -> bool {
        !self.current_result_set_has_been_read_till_end
    }

    fn close(&mut self) -> impl Future<Output = TdsResult<()>> + Send {
        self.close_query()
    }
}

/// Opaque identity for a managed prepared statement.
///
/// Issued by [`TdsClient::execute_prepared`] the first time a statement is
/// materialized, and used to key the issuing client's private server-handle
/// map. Ids are unique and never reused within the lifetime of the client that
/// issued them.
///
/// They are **not** globally unique across clients yet (AB#47098): the counter
/// restarts from the same value on each client, so a statement must only be
/// executed or unprepared with the [`TdsClient`] that materialized it. Using it
/// with a different client can alias that client's unrelated handle instead of
/// re-preparing. ODBC upholds this because an `HSTMT` is bound to one
/// connection; direct `mssql-tds` consumers must not share a statement across
/// clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatementId(u64);

impl StatementId {
    pub(crate) fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

#[cfg(any(test, feature = "test-util"))]
impl StatementId {
    /// Builds a `StatementId` from a raw value, for tests that need to seed a
    /// statement's identity without a live server.
    #[doc(hidden)]
    pub fn from_raw_for_test(raw: u64) -> Self {
        Self(raw)
    }
}

/// A logical prepared statement: the SQL to (re)prepare plus its client-issued
/// identity once materialized.
///
/// The server handle is an implementation detail the [`TdsClient`] owns and
/// resolves from [`id`](Self::id) — callers never touch raw handle ids or
/// epochs. If the connection reconnects, the next
/// [`execute_prepared`](TdsClient::execute_prepared) transparently re-prepares
/// against the new session.
///
// Not `Clone`: clones would share one id, so unpreparing either would silently
// unmaterialize the other.
#[derive(Debug)]
pub struct PreparedStatement {
    sql: String,
    id: Option<StatementId>,
    /// Parameter names of the live plan's `@params` declaration, in order;
    /// `None` when unknown.
    declaration: Option<Box<[String]>>,
}

impl PreparedStatement {
    /// Creates an unmaterialized prepared statement for `sql`. The server handle
    /// is created lazily on the first [`TdsClient::execute_prepared`].
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            id: None,
            declaration: None,
        }
    }

    /// The client-issued identity, once the statement has been materialized by
    /// [`TdsClient::execute_prepared`]. `None` before the first execute.
    pub fn id(&self) -> Option<StatementId> {
        self.id
    }

    /// Removes and returns the statement's identity, leaving it unmaterialized
    /// with its SQL intact. The caller owns releasing the associated server
    /// handle via [`TdsClient::unprepare`].
    pub fn take_id(&mut self) -> Option<StatementId> {
        self.declaration = None;
        self.id.take()
    }

    /// The SQL text this statement prepares.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    fn materialize(&mut self, id: StatementId, declaration: Box<[String]>) {
        self.id = Some(id);
        self.declaration = Some(declaration);
    }

    /// `sp_execute` binds `values` by ordinal only when they arrive in the
    /// order the plan declared them. A caller may supply names in another
    /// order, and a plan of unknown origin has no recorded declaration.
    fn value_binding<'p>(
        &self,
        values: impl IntoIterator<Item = &'p RpcParameter>,
    ) -> ValueBinding {
        let Some(declaration) = &self.declaration else {
            return ValueBinding::ByName;
        };
        let mut declared = declaration.iter();
        let in_order = values
            .into_iter()
            .all(|value| value.name.as_ref() == declared.next())
            && declared.next().is_none();
        if in_order {
            ValueBinding::ByOrdinal
        } else {
            ValueBinding::ByName
        }
    }
}

/// Names of `values` in order: the declaration `build_parameter_list_string`
/// produces from them.
fn declared_names<'p>(values: impl IntoIterator<Item = &'p RpcParameter>) -> Box<[String]> {
    values
        .into_iter()
        .filter_map(|value| value.name.clone())
        .collect()
}

#[cfg(any(test, feature = "test-util"))]
impl PreparedStatement {
    /// Builds a statement already carrying an identity, for tests that need to
    /// exercise handle-lifecycle transitions without a live server.
    #[doc(hidden)]
    pub fn materialized_for_test(sql: impl Into<String>, id: StatementId) -> Self {
        Self {
            sql: sql.into(),
            id: Some(id),
            declaration: None,
        }
    }
}

/// Per-execution options shared by every `execute*` entry point on
/// [`TdsClient`].
///
/// All fields default to "inherit the connection's behavior", so
/// [`ExecuteOptions::default()`] (or passing `()`, which converts via
/// [`From`]) reproduces the implicit defaults. New per-command capabilities are
/// added here as new defaulted fields — never as new methods or changed
/// signatures — keeping the `execute*` surface forward-compatible.
#[derive(Default, Clone)]
pub struct ExecuteOptions<'a> {
    /// Per-request timeout in seconds. Both `None` and `Some(0)` mean no
    /// client-side timeout (unlimited); a positive value bounds the command,
    /// with connection-recovery time charged against it.
    pub timeout: Option<u32>,
    /// Optional [`CancelHandle`] for cooperative cancellation. A child token is
    /// derived so cancelling aborts the request without tearing down the
    /// connection.
    pub cancel: Option<&'a CancelHandle>,
    /// Per-command Always Encrypted override. Defaults to
    /// [`ExecutionColumnEncryptionSetting::UseConnectionSetting`] (inherit the
    /// connection). Only has effect when the server acknowledged the Column
    /// Encryption feature during login.
    pub column_encryption: ExecutionColumnEncryptionSetting,
    /// What a failed statement does to the rest of the batch. Defaults to
    /// [`BatchErrorMode::Abort`], the behaviour every caller had before this
    /// option existed.
    ///
    /// Honoured by [`execute`](TdsClient::execute), which sends a SQL batch, and
    /// by nothing else: the RPC entry points (`execute_sp_*`, prepared execution,
    /// `unprepare`) and transaction requests use [`BatchErrorMode::Abort`] and
    /// log at debug level when given `Continue`. Prepared batches report per-row
    /// errors through [`PreparedBatchResult`].
    pub on_error: BatchErrorMode,
}

/// What a statement error does to the rest of a SQL batch; set per command
/// through [`ExecuteOptions::on_error`].
///
/// A batch such as `SELECT 1; RAISERROR('boom', 16, 1); SELECT 2` has a result
/// after the failing statement. The modes differ in whether it can be read.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BatchErrorMode {
    /// The first statement error drains the rest of the response and is
    /// returned as [`SqlServerError`](crate::error::Error::SqlServerError);
    /// results after it are discarded and the batch is closed.
    #[default]
    Abort,
    /// A statement error is returned as
    /// [`SqlServerError`](crate::error::Error::SqlServerError) from the call
    /// that met it — [`execute`](TdsClient::execute),
    /// [`advance`](TdsClient::advance), or [`next_row`](ResultSet::next_row) —
    /// without draining. The batch stays open, so
    /// [`advance`](TdsClient::advance) moves on to the results after it; errors
    /// therefore arrive in order with rows and messages, on the one channel
    /// every other failure uses. This is ODBC's `SQLMoreResults` after a
    /// statement returns `SQL_ERROR`.
    ///
    /// [`has_open_batch`](TdsClient::has_open_batch) tells the two kinds of
    /// `Err` apart: `true` after a statement error the batch continues past,
    /// `false` when the batch has ended. A fatal error (severity >= 20) or a
    /// transport failure still closes the batch and retires the connection.
    ///
    /// A failed statement is one `Err`, carrying every ERROR the server sent for
    /// it (it can send several) in [`SqlServerDiagnostics`](crate::error::SqlServerDiagnostics).
    /// An error inside a row set is returned by `next_row` once the DONE ending
    /// that row set has been read; rows read before it are kept, and `advance`
    /// moves on. [`close_query`](TdsClient::close_query) drains the rest of the
    /// batch regardless and returns the errors it skipped.
    Continue,
}

impl<'a> ExecuteOptions<'a> {
    /// Creates default options (inherit all connection behavior).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a per-request timeout, in seconds. `0` means unlimited (no
    /// deadline), the same as the `None` default — including on the managed
    /// [`execute_prepared`](TdsClient::execute_prepared) /
    /// [`unprepare`](TdsClient::unprepare) paths, where `timeout_secs(0)` now
    /// runs unbounded instead of returning a timeout error.
    pub fn timeout_secs(mut self, seconds: u32) -> Self {
        self.timeout = Some(seconds);
        self
    }

    /// Attaches a cancellation handle.
    pub fn cancel(mut self, handle: &'a CancelHandle) -> Self {
        self.cancel = Some(handle);
        self
    }

    /// Overrides the Always Encrypted behavior for this command only.
    pub fn column_encryption(mut self, setting: ExecutionColumnEncryptionSetting) -> Self {
        self.column_encryption = setting;
        self
    }

    /// Chooses what a statement error does to the rest of the batch; see
    /// [`BatchErrorMode`].
    ///
    /// Honoured by [`execute`](TdsClient::execute) only. Every other entry point
    /// that takes [`ExecuteOptions`] — `execute_sp_executesql`, prepared
    /// execution, `unprepare`, transaction requests — uses
    /// [`BatchErrorMode::Abort`] and logs at debug level when given `Continue`.
    pub fn on_error(mut self, mode: BatchErrorMode) -> Self {
        self.on_error = mode;
        self
    }
}

impl From<()> for ExecuteOptions<'_> {
    fn from(_: ()) -> Self {
        Self::default()
    }
}

/// The result the client is positioned on after an `execute*` call or an
/// [`advance()`](TdsClient::advance).
///
/// This is the lossless, statement-wise view of a batch: every statement that
/// returns rows, carries an update count, or produced a message is surfaced as its
/// own result (matching msodbcsql's `SQLMoreResults` and JDBC's
/// `getMoreResults`/`getUpdateCount`). Consumers that only care about
/// row-returning result sets can collapse no-row statements with
/// [`advance_to_rows()`](TdsClient::advance_to_rows). A pure no-op statement
/// with neither a count nor a message (e.g. a bare `CREATE TABLE`) is collapsed
/// and never surfaces as [`NoRows`](Self::NoRows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementResult {
    /// A row-returning result set (e.g. `SELECT`). Column metadata is available
    /// via [`TdsClient::get_metadata`] and rows via the [`ResultSet`] API.
    Rows,
    /// A statement that produced no result set but is still individually
    /// navigable. `rows_affected` is `Some(n)` when the statement's DONE token
    /// carried an update count (DML), or `None` for a message-only statement
    /// (`PRINT` / low-severity `RAISERROR`) or plain DDL. Messages are drained
    /// separately via [`take_info_messages`](TdsClient::take_info_messages).
    NoRows {
        /// Rows affected, when the DONE token carried a COUNT that was not
        /// tagged `SQLSELECT` — see
        /// [`TdsClient::last_rows_affected`] for why assignment counts are
        /// excluded. `None` otherwise, including for a `SQLSELECT` count that
        /// only surfaces because the statement also raised a message.
        rows_affected: Option<u64>,
    },
    /// No more statements remain in the batch; the connection is idle.
    End,
}

/// Internal boundary kind produced by
/// [`advance_to_result_boundary`](TdsClient::advance_to_result_boundary),
/// before it is mapped to the public [`StatementResult`].
#[derive(Debug)]
enum ResultBoundaryKind {
    /// A row-returning result set; carries its column metadata.
    RowSet(Arc<ColMetadataToken>),
    /// A no-row statement (DML count, message-only, or DDL).
    NoRows { rows_affected: Option<u64> },
    /// End of batch.
    End,
}

/// Async result set iteration through statically dispatched futures.
///
/// The returned futures are native, unboxed futures with an explicit [`Send`]
/// guarantee.
///
/// # Dyn compatibility
///
/// This trait is intentionally not dyn-compatible and cannot be used through
/// `dyn ResultSet`. This is a breaking change for trait-object consumers and for
/// implementations written with `#[async_trait]`; concrete call sites can keep
/// awaiting the methods unchanged, while implementations must return native
/// `Send` futures.
pub trait ResultSet {
    /// Returns the metadata of the result set.
    /// This metadata includes information about the columns in the result set.
    fn get_metadata(&self) -> &Vec<ColumnMetadata>;

    /// Returns the sensitivity classification the server sent with this
    /// result set's column metadata.
    ///
    /// `None` when the result set is unclassified, when there is no current
    /// result set, or when Data Classification was not negotiated at login
    /// (see
    /// [`ClientContext::requested_data_classification_version`](crate::connection::client_context::ClientContext::requested_data_classification_version)).
    /// Available as soon as the result set is positioned, before any row is
    /// read, and until the next result set, request, or cancellation.
    fn data_classification(&self) -> Option<&DataClassificationMetadata> {
        None
    }

    /// Returns the next row of data as a vector of column values.
    /// If there is no more data, it returns None.
    fn next_row(&mut self) -> impl Future<Output = TdsResult<Option<Vec<ColumnValues>>>> + Send;

    /// Decodes the next row directly into a [`RowWriter`], returning `true` if
    /// a row was written or `false` when the result set is exhausted.
    ///
    /// This is the bulk push path: it decodes a full row into `writer` and does
    /// not pause. The ODBC column-at-a-time pull path uses the client cursor
    /// (`next_row_cursor` / `read_row_column`) instead.
    /// Concrete [`TdsClient`] receivers use [`TdsClient::next_row_into`] to keep
    /// the writer statically dispatched. Calls through this trait remain
    /// statically dispatched because [`ResultSet`] is not dyn-compatible.
    ///
    /// # Errors
    ///
    /// Returns a usage error if called while a pull-cursor row is still
    /// partially read. Draining that row here would silently discard it and
    /// return the *next* one, so callers must first finish the row with
    /// `next_row_cursor`. A fully-consumed or absent row is fine.
    fn next_row_into(
        &mut self,
        writer: &mut (dyn RowWriter + Send),
    ) -> impl Future<Output = TdsResult<bool>> + Send;

    /// Returns `true` if the result set may still contain unread rows.
    fn maybe_has_unread_rows(&self) -> bool;

    /// Iterates over the result set, and marks it as closed. After calling close, the next_row method,
    /// will always return None.
    fn close(&mut self) -> impl Future<Output = TdsResult<()>> + Send;
}

#[cfg(test)]
#[path = "tds_client/tests.rs"]
mod tests;

#[cfg(test)]
mod procedure_name_quoting_tests {
    use super::quote_procedure_name;

    #[test]
    fn regular_parts_are_bracketed() {
        assert_eq!(quote_procedure_name("p").unwrap(), "[p]");
        assert_eq!(quote_procedure_name("dbo.p").unwrap(), "[dbo].[p]");
        assert_eq!(quote_procedure_name("db.dbo.p").unwrap(), "[db].[dbo].[p]");
        // An empty middle part is legal: db..proc.
        assert_eq!(quote_procedure_name("db..p").unwrap(), "[db]..[p]");
    }

    #[test]
    fn delimited_parts_are_decoded_and_requoted() {
        assert_eq!(quote_procedure_name("[my proc]").unwrap(), "[my proc]");
        assert_eq!(
            quote_procedure_name("[db].[dbo].[my proc]").unwrap(),
            "[db].[dbo].[my proc]"
        );
        assert_eq!(quote_procedure_name("\"q p\"").unwrap(), "[q p]");
        assert_eq!(quote_procedure_name("[p]];q]").unwrap(), "[p]];q]");
        assert_eq!(quote_procedure_name("\"p\"\";q\"").unwrap(), "[p\";q]");
    }

    #[test]
    fn group_numbers_survive() {
        assert_eq!(quote_procedure_name("p;2").unwrap(), "[p];2");
        assert!(quote_procedure_name("p;").is_err());
        assert!(quote_procedure_name("p;x").is_err());
        assert_eq!(quote_procedure_name("[p;q]").unwrap(), "[p;q]");
        assert_eq!(quote_procedure_name("[p;q];2").unwrap(), "[p;q];2");
        assert_eq!(quote_procedure_name("\"p;q\";2").unwrap(), "[p;q];2");
        assert_eq!(quote_procedure_name("[p]];q];2").unwrap(), "[p]];q];2");
        for name in ["[p;q];", "[p;q];x", "[p;q];2;3", "[p;q];2--x"] {
            assert!(quote_procedure_name(name).is_err(), "{name}");
        }
    }

    /// The point of the quoting: nothing an application can put in a procedure
    /// name may escape the identifier and become a second statement.
    #[test]
    fn injection_attempts_stay_inside_the_identifier() {
        for name in [
            "p; DROP TABLE t",
            "p--comment",
            "p'x'",
            "p]; DROP TABLE t--",
            "p /* c */",
        ] {
            // Either outcome is safe: a name that cannot be a group number is
            // rejected outright, and anything else is bracketed so the payload
            // stays inside the identifier.
            let Ok(quoted) = quote_procedure_name(name) else {
                continue;
            };
            assert!(quoted.starts_with('['), "{name} -> {quoted}");
            assert!(quoted.ends_with(']'), "{name} -> {quoted}");
            let inner = &quoted[1..quoted.len() - 1];
            assert!(
                !inner.contains(']') || inner.contains("]]"),
                "{name} -> {quoted} leaves an unescaped bracket"
            );
        }
        // A closing bracket is doubled, not passed through.
        assert_eq!(quote_procedure_name("a]b").unwrap(), "[a]]b]");
    }

    #[test]
    fn unterminated_and_overlong_names_are_rejected() {
        for name in [
            "[unclosed",
            "a.b.c.d.e",
            "[p]x",
            "[p]/*x*/",
            "\"p\"x",
            "",
            ".p",
            "p.",
        ] {
            assert!(quote_procedure_name(name).is_err(), "{name}");
        }
    }
}
