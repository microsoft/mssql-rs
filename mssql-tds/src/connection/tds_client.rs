// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::connection::bulk_copy::{BulkCopyOptions, BulkLoadRow, ResolvedColumnMapping};
use crate::connection::bulk_copy_state::ATTENTION_TIMEOUT_SECONDS;
use crate::connection::client_context::{ClientContext, ExecutionColumnEncryptionSetting};
use crate::connection::mars::{MarsConnection, RequestInterval};
use crate::connection::session_recovery::{RecoveryContext, SessionRecoveryData};
use crate::connection::transport::any_transport::AnyTransport;
use crate::connection::transport::network_transport::{
    NetworkTransport, SmpSettlement, SmpTransportTemplate,
};
use crate::connection::transport::smp::shared::TrackedSendHandle;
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
    ParameterName, RequestText, RpcParameter, StatusFlags, StreamedSqlType,
    build_parameter_list_string,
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
use crate::token::tokens::{SessionStateToken, SqlCollation};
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
use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroU32;
use tracing::{debug, error, info, instrument, warn};

use crate::{
    core::{CancelHandle, NegotiatedEncryptionSetting, TdsResult},
    query::metadata::ColumnMetadata,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

mod always_encrypted;
mod bulk_load;
mod diagnostics;
mod execute;
mod lifecycle;
mod liveness;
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
pub(crate) const FATAL_ERROR_SEVERITY: u8 = 20;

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
        param_name: ParameterName,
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
    /// The RPC is paused before a data-at-execution value that the ODBC layer
    /// must convert from its collected chunks before serialization.
    awaiting_deferred: bool,
}

#[derive(Debug)]
struct StreamedPreparedContext {
    issued_id: Option<StatementId>,
    /// Parameter names of the issued plan's declaration, in order.
    declaration: Box<[ParameterName]>,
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

/// A result set's metadata and classification, detached from a client once a
/// response ends so a caller can retain them while releasing or reusing the
/// session client.
// Consumed by MARS request result-set retention in a follow-up PR (#953).
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct ResultSetDescription {
    metadata: Arc<ColMetadataToken>,
    classification: Option<Box<ResultSetClassification>>,
}

#[allow(dead_code)]
impl ResultSetDescription {
    pub(crate) fn columns(&self) -> &Vec<ColumnMetadata> {
        &self.metadata.columns
    }

    pub(crate) fn data_classification(&self) -> Option<&DataClassificationMetadata> {
        let entry = self.classification.as_deref()?;
        Arc::ptr_eq(&self.metadata, &entry.metadata).then_some(&entry.classification)
    }

    pub(crate) fn clear_classification(&mut self) {
        let Self {
            metadata: _,
            classification,
        } = self;
        *classification = None;
    }
}

/// A read-only view of the current TDS session ID for a logical client.
#[derive(Clone, Debug, Default)]
pub struct TdsServerSpid(Arc<AtomicU16>);

impl TdsServerSpid {
    /// Reads the last packet header's SPID without borrowing the client or doing I/O.
    pub fn get(&self) -> u16 {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn update(&self, spid: u16) {
        self.0.store(spid, Ordering::Relaxed);
    }
}

/// Disposition of a MARS child [`TdsClient`] evaluated before check-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum MarsClientCheckin {
    Clean,
    Reject,
    DeferCleanOrphan,
    Invalidate,
    Retire,
}

/// Per-client MARS bookkeeping, boxed inside [`TdsClient`] so non-MARS clients
/// pay zero heap allocation and only an `Option<Box<_>>` pointer inline.
#[derive(Debug)]
struct MarsClientState {
    is_child_session: bool,
    reset_acked: bool,
    /// The reset this session carried was withdrawn with its message, for the
    /// holder of the carrier guard to re-arm on the connection.
    reset_withdrawn: bool,
    /// When the request this session client serves was admitted, relative to the
    /// connection's other requests.
    request_interval: Option<RequestInterval>,
    /// `SharedEnvState::database_change_count` last synced into `negotiated_settings`.
    synced_env_version: Option<u64>,
    /// Once-only per-checkout disposition shared with any `ResetCarrierGuard`
    /// and `SmpTransportIo`.
    disposition: Arc<crate::connection::mars::MarsClientDisposition>,
}

#[allow(dead_code)]
impl MarsClientState {
    fn new_child() -> Self {
        Self {
            is_child_session: true,
            reset_acked: false,
            reset_withdrawn: false,
            request_interval: None,
            synced_env_version: None,
            disposition: Arc::new(crate::connection::mars::MarsClientDisposition::new()),
        }
    }

    fn reset_for_reuse(&mut self) {
        let Self {
            is_child_session,
            reset_acked,
            reset_withdrawn,
            request_interval,
            // Cleared until W1-6 invalidates per local env ENVCHANGE.
            synced_env_version,
            disposition,
        } = self;
        debug_assert!(*is_child_session);
        *reset_acked = false;
        *reset_withdrawn = false;
        *request_interval = None;
        *synced_env_version = None;
        *disposition = Arc::new(crate::connection::mars::MarsClientDisposition::new());
    }
}

/// Active TDS connection to a SQL Server instance.
///
/// Created by [`TdsConnectionProvider::create_client()`](crate::connection_provider::tds_connection_provider::TdsConnectionProvider::create_client).
/// Provides methods for executing queries, managing transactions, and bulk copy.
#[derive(Debug)]
pub struct TdsClient {
    pub(crate) transport: AnyTransport,
    shared_server_spid: Option<TdsServerSpid>,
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
    /// that metadata's allocation and surfaced only while it is
    /// `current_metadata`. A repeated COLMETADATA can share the previous
    /// result set's allocation, so `read_result_set_classification` replaces
    /// this for every COLMETADATA that becomes current.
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
    /// A forced [`probe_connection_dead`](Self::probe_connection_dead) found
    /// the socket dead. See that method for why this is kept apart from the
    /// transport's known-dead verdict.
    probe_found_dead: bool,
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
    output_names_by_ordinal: Vec<(u16, ParameterName)>,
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

    /// Set while a transaction-manager response is being read. Still set at
    /// the next request boundary means that read's future was dropped partway
    /// through the response; see `settle_abandoned_transaction_response`.
    transaction_response_pending: bool,

    /// Set while [`abandon_query`](Self::abandon_query) discards a response:
    /// discarded output parameters are not decrypted, as on the ATTENTION path.
    discarding_response: bool,

    /// Empty metadata vector for returning when no metadata is available
    empty_metadata: Vec<ColumnMetadata>,

    // Active PLP stream state when row decoding paused at a PLP target column.
    active_row_read_state: ActiveRowReadState,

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
/// ending the recovery with [`TimeoutError`](crate::error::Error::TimeoutError),
/// when it would not fit. Cancellation and errors other than transient connect
/// errors end the recovery at once; exhausting `connect_retry_count` within the
/// budget returns [`SessionRecoveryFailed`](crate::error::Error::SessionRecoveryFailed),
/// while running out of time before the first attempt, between attempts, or
/// during the last attempt returns [`TimeoutError`](crate::error::Error::TimeoutError).
pub(crate) async fn reconnect_with_policy(
    client_context: &ClientContext,
    snapshot: &SessionRecoveryData,
    timeout: Duration,
    cancel_handle: Option<&CancelHandle>,
) -> TdsResult<ConnectionParts> {
    use crate::connection_provider::tds_connection_provider::{TdsConnectionProvider, boxed};
    use crate::error::Error;

    let deadline = Instant::now() + timeout;
    let connect_retry_count = client_context.connect_retry_count;
    let connect_retry_interval = Duration::from_secs(client_context.connect_retry_interval as u64);
    let transport_context = &client_context.transport_context;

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
        // `connect_timeout` above only bounds the TCP-connect step inside
        // `connect_with_transport_context`; DNS resolution ahead of it is
        // otherwise unbounded here. Wrap the whole attempt (DNS through
        // login) in `remaining` too, so a slow resolver can't make a
        // single reconnect attempt outlive the overall reconnect deadline.
        let connect_result = CancelHandle::run_until_cancelled(
            cancel_handle,
            attempt_within(
                remaining,
                boxed(|| {
                    TdsConnectionProvider::connect_with_transport_context(
                        &reconnect_ctx,
                        transport_context,
                        Some(Box::new(snapshot.clone())),
                        None,
                    )
                }),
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
                // msodbcsql ConnectionRecoveryManager::Wait distinguishes a
                // statement deadline from exhaustion, even on the last attempt.
                if Instant::now() >= deadline {
                    break;
                }
                if attempt + 1 == connect_retry_count {
                    return Err(Error::SessionRecoveryFailed {
                        attempts: connect_retry_count,
                        message: e.to_string(),
                    });
                }
            }
        }
    }

    Err(Error::TimeoutError(crate::error::TimeoutErrorType::String(
        "Insufficient time to complete session recovery".into(),
    )))
}

impl Drop for TdsClient {
    fn drop(&mut self) {
        let Some(mars) = self.mars.take() else {
            return;
        };
        let Some(state) = self.mars_state.as_ref() else {
            return;
        };
        if !state.is_child_session {
            return;
        }
        // Runs before Rust drops `self.transport`, so `Retire` aborts the
        // multiplexer before `SmpSession::drop` can enqueue any `SMUX_FIN`.
        mars.dispose_non_clean_client(self);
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

        let mut client = Self::from_parts(
            transport,
            negotiated_settings,
            execution_context,
            recovery_context,
        );
        // Login just read a complete response.
        client.start_response_clock();
        client
    }

    /// Constructs an internal per-SMP-session [`TdsClient`] backed by a logical
    /// `[MC-SMP]` session on `mars`.
    #[allow(dead_code)]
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

    /// A plain client with no command started.
    fn from_parts(
        transport: AnyTransport,
        negotiated_settings: NegotiatedSettings,
        execution_context: ExecutionContext,
        recovery_context: RecoveryContext,
    ) -> Self {
        Self {
            transport,
            shared_server_spid: None,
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
            probe_found_dead: false,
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
            transaction_response_pending: false,
            discarding_response: false,
            empty_metadata: Vec::new(),
            active_row_read_state: ActiveRowReadState::Idle,
            row_already_positioned: false,
            parked_token: None,
            #[cfg(test)]
            reconnect_elapsed_for_test: None,
            streamed_write_state: StreamedWriteState::Idle,
            #[cfg(feature = "test-util")]
            reset_ack_filter: None,
        }
    }
}

#[allow(dead_code)]
impl TdsClient {
    pub(crate) fn arm_mars_reset_carrier(
        &mut self,
        mode: ResetConnectionMode,
        dispatch_gate: Arc<crate::connection::transport::smp::shared::CarrierDispatchGate>,
        on_reset_enqueued: Arc<dyn Fn(Option<TrackedSendHandle>) + Send + Sync>,
    ) {
        if let Some(state) = self.mars_state.as_mut() {
            state.reset_acked = false;
            state.reset_withdrawn = false;
        }
        self.transport.as_writer().set_reset_mode(mode);
        self.reset_state = ResetAckState::Armed(mode);
        if let Some(net) = self.transport.as_network_mut() {
            net.set_on_reset_enqueued(Some(on_reset_enqueued));
            net.set_reset_dispatch_gate(Some(dispatch_gate));
        }
    }

    pub(crate) fn reconcile_mars_refused_start(&mut self) {
        if let Some(net) = self.transport.as_network_mut() {
            net.reconcile_refused_start();
        }
    }

    pub(crate) fn clear_mars_refused_reset_state(&mut self) {
        self.reconcile_mars_refused_start();
        if matches!(self.reset_state, ResetAckState::Armed(_)) {
            self.reset_state = ResetAckState::Idle;
        }
    }

    pub(crate) fn disarm_mars_drop(&mut self) {
        self.mars = None;
    }

    pub(crate) fn mars_disposition(
        &self,
    ) -> Option<Arc<crate::connection::mars::MarsClientDisposition>> {
        self.mars_state.as_ref().map(|s| Arc::clone(&s.disposition))
    }

    pub(crate) fn is_mars_disposed(&self) -> bool {
        self.mars_state
            .as_ref()
            .is_some_and(|s| s.disposition.is_disposed())
    }

    pub(crate) fn claim_mars_disposal(&self) -> bool {
        self.mars_state
            .as_ref()
            .is_none_or(|s| s.disposition.claim_disposal())
    }

    pub(crate) fn claim_mars_invalidation(&self) -> bool {
        self.mars_state
            .as_ref()
            .is_none_or(|s| s.disposition.claim_invalidation())
    }

    pub(crate) fn mars_reset_was_acknowledged(&self) -> bool {
        self.mars_state.as_ref().is_some_and(|s| s.reset_acked)
    }

    pub(crate) fn take_mars_reset_withdrawn(&mut self) -> bool {
        self.mars_state
            .as_mut()
            .is_some_and(|s| std::mem::take(&mut s.reset_withdrawn))
    }

    pub(crate) fn bind_mars_request(&mut self, request: Option<RequestInterval>) {
        if let Some(state) = self.mars_state.as_mut() {
            state.request_interval = request;
        }
    }

    pub(crate) fn take_network_transport_with_template(
        &mut self,
        template: &SmpTransportTemplate,
    ) -> Option<NetworkTransport> {
        let placeholder =
            AnyTransport::network(NetworkTransport::from_smp_template_parked(template));
        std::mem::replace(&mut self.transport, placeholder).into_network()
    }

    /// Whether any buffered, parked, or queued unread data on this client
    /// carries a fatal server error (`DONE_SRVERROR` or class-20+ `ERROR`),
    /// including verified token boundaries recorded by `NetworkTransport`
    /// (post-`COLMETADATA`, post-`ROW`, post-`DONE(MORE)`, and exact non-EOM
    /// packet boundaries) where `inbound_fatal_scanner`'s raw prefix walker
    /// stopped at `0x81`.
    pub(crate) fn has_unread_fatal_error(&self) -> bool {
        let parked_fatal = self.parked_token.as_deref().is_some_and(|tok| match tok {
            Tokens::Error(err) => err.severity >= FATAL_ERROR_SEVERITY,
            Tokens::Done(d) | Tokens::DoneProc(d) | Tokens::DoneInProc(d) => {
                d.status.contains(DoneStatus::SERVER_ERROR)
            }
            _ => false,
        });
        if parked_fatal {
            return true;
        }
        self.transport
            .as_network()
            .is_some_and(NetworkTransport::unread_has_fatal_error)
    }

    /// Evaluates check-in disposition *before* `prepare_for_mars_cache` clears
    /// state, returning `(verdict, inspected_epochs)` where `inspected_epochs`
    /// is strictly the pre-classification watermark (for `Clean`/`Reject`/
    /// `DeferCleanOrphan`) or the exact `(enqueued, dequeued)` epochs observed
    /// under `entry.core` during fatal scanning (for `Invalidate`), never a
    /// post-classification read (`#2`).
    pub(crate) fn classify_for_mars_cache_with_epochs(
        &self,
    ) -> (MarsClientCheckin, Option<(u64, u64)>) {
        let session = self
            .transport
            .as_network()
            .and_then(NetworkTransport::smp_session_weak)
            .and_then(|w| w.upgrade());
        // Sample pre-classification watermark BEFORE running any checks (`#2`).
        let pre_epochs = session
            .as_deref()
            .map(crate::connection::transport::smp::SmpSession::payload_epochs);
        let verdict = self.classify_for_mars_cache();
        #[cfg(test)]
        if let Some(disp) = self.mars_disposition() {
            disp.maybe_pause_after_classify_for_test();
        }
        if verdict == MarsClientCheckin::Invalidate {
            let has_attached_carrier = self
                .transport
                .as_network()
                .is_some_and(NetworkTransport::has_carrier_disposition);
            if has_attached_carrier
                && let (Some(sess), Some(disp)) = (session.as_deref(), self.mars_disposition())
            {
                let (in_flight, _, fatal, _, exact_epochs) =
                    disp.inspect_queue_and_exact_epochs(Some(sess));
                if !in_flight {
                    if fatal {
                        return (MarsClientCheckin::Retire, exact_epochs.or(pre_epochs));
                    }
                    return (MarsClientCheckin::Invalidate, exact_epochs.or(pre_epochs));
                }
            }
            // Detached/ordinary children (or an attached carrier whose
            // dequeue mirror is momentarily mid-flight) scan using the
            // transport's authoritative `inbound_fatal_scanner` under
            // `entry.core` so unscanned epochs are never certified (`Round-20 #4`).
            if let Some((fatal, exact_epochs)) = self
                .transport
                .as_network()
                .and_then(NetworkTransport::scan_smp_queue_with_exact_epochs)
            {
                if fatal {
                    return (MarsClientCheckin::Retire, Some(exact_epochs));
                }
                return (MarsClientCheckin::Invalidate, Some(exact_epochs));
            }
            return (MarsClientCheckin::Invalidate, pre_epochs);
        }
        (verdict, pre_epochs)
    }

    pub(crate) fn smp_inbound_fatal_scanner_clone(
        &self,
    ) -> Option<crate::connection::transport::network_transport::UnframedTdsServerErrorScanner>
    {
        self.transport
            .as_network()
            .and_then(NetworkTransport::smp_inbound_fatal_scanner_clone)
    }

    /// Evaluates check-in disposition *before* `prepare_for_mars_cache` clears state.
    pub(crate) fn classify_for_mars_cache(&self) -> MarsClientCheckin {
        let settlement = self
            .transport
            .as_network()
            .map(NetworkTransport::smp_settlement);
        let rx_probe = self
            .transport
            .as_network()
            .and_then(NetworkTransport::probe_smp_rx_payload);
        // Only consult `s.disposition`'s incremental scanner when this
        // transport actually has `carrier_disposition` attached (an active,
        // unacknowledged, unwithdrawn reset carrier); ordinary and detached
        // children rely solely on `NetworkTransport::unread_has_fatal_error`'s
        // byte-0-aligned `inbound_fatal_scanner`.
        let has_attached_carrier = self
            .transport
            .as_network()
            .is_some_and(NetworkTransport::has_carrier_disposition);
        let unverified_carrier_history = self
            .mars_state
            .as_ref()
            .filter(|s| has_attached_carrier && !s.reset_acked && !s.reset_withdrawn);
        let fatal_carrier_history = unverified_carrier_history.is_some_and(|s| {
            let session = self
                .transport
                .as_network()
                .and_then(NetworkTransport::smp_session_weak)
                .and_then(|w| w.upgrade());
            s.disposition.has_fatal_including_queue(session.as_deref())
        });
        let dirty_carrier_history =
            unverified_carrier_history.is_some_and(|s| s.disposition.is_dirty_inbound());
        if self.transaction_response_pending
            || matches!(self.reset_state, ResetAckState::AwaitingAck)
            || fatal_carrier_history
            || rx_probe == Some(Some(true))
            || self.has_unread_fatal_error()
            || matches!(
                settlement,
                Some(
                    SmpSettlement::Withdrawal
                        | SmpSettlement::Attention
                        | SmpSettlement::Unsettleable
                )
            )
        {
            return MarsClientCheckin::Retire;
        }
        let skips_response = self.has_open_batch()
            || !matches!(self.streamed_write_state, StreamedWriteState::Idle)
            || !matches!(self.active_row_read_state, ActiveRowReadState::Idle)
            || self.parked_token.is_some()
            || self.statement_error_completion_pending
            || self.failed_statement_done_pending
            || dirty_carrier_history
            || self.transport.as_network().is_some_and(|net| {
                net.has_unapplied_attention_settlement()
                    || (net.smp_settlement().skips_response()
                        && !net.is_clean_peer_fin_without_payload_with_rx_probe(rx_probe)
                        && !net.is_clean_physically_dead_without_payload())
            });
        if skips_response {
            if self
                .transport
                .as_network()
                .is_some_and(|net| net.is_clean_losing_carrier_awaiting_rx_probe(rx_probe))
            {
                return MarsClientCheckin::DeferCleanOrphan;
            }
            // Refresh an inconclusive (`Some(None)`) probe via the direct
            // non-I/O helper (`Round-28 #1`), preserving any earlier positive
            // (`Some(Some(true))` already returned `Retire` above), so a free
            // cell with `task_wanted = true` or a transient hold that cleared
            // before this decision never falsely aborts healthy siblings.
            let rx_probe = if rx_probe == Some(None) {
                self.transport
                    .as_network()
                    .and_then(NetworkTransport::probe_smp_rx_payload_direct)
            } else {
                rx_probe
            };
            if self
                .transport
                .as_network()
                .is_some_and(|net| net.rx_probe_is_unscannable(rx_probe))
            {
                return MarsClientCheckin::Retire;
            }
            return MarsClientCheckin::Invalidate;
        }
        let is_child = self.mars_state.as_ref().is_some_and(|s| s.is_child_session);
        #[cfg(feature = "test-util")]
        let has_filter = self.reset_ack_filter.is_some();
        #[cfg(not(feature = "test-util"))]
        let has_filter = false;
        if is_child
            && !self.probe_found_dead
            && !has_filter
            && settlement == Some(SmpSettlement::Clean)
        {
            MarsClientCheckin::Clean
        } else {
            MarsClientCheckin::Reject
        }
    }

    /// Resets per-command state and breaks the `Arc<MarsConnection>` back-link.
    /// `MarsSessionCache::push_clean_client` handles transport reader reset and
    /// SMP receive-arena release via `prepare_for_session_cache`.
    pub(crate) fn prepare_for_mars_cache(&mut self) {
        // Exhaustive destructuring ensures any field added to `TdsClient` must
        // be explicitly reset or justified for reuse.
        let Self {
            transport: _,
            shared_server_spid,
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
            probe_found_dead,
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
            transaction_response_pending,
            discarding_response,
            empty_metadata,
            active_row_read_state,
            row_already_positioned,
            parked_token,
            #[cfg(test)]
            reconnect_elapsed_for_test,
            streamed_write_state,
            #[cfg(feature = "test-util")]
            reset_ack_filter,
        } = self;

        *shared_server_spid = None;
        *mars = None;
        execution_context.reset_for_mars_reuse();
        if let Some(state) = mars_state.as_mut() {
            state.reset_for_reuse();
        }
        *reset_state = ResetAckState::Idle;
        *current_metadata = None;
        *current_data_classification = None;
        *current_decryptor = None;
        *buffered_row_support = None;
        count_map.clear();
        *requests_admitted = 0;
        *probe_found_dead = false;
        *last_rows_affected = -1;
        dml_result_counts.clear();
        *prepared_batch = None;
        *batch_error_mode = BatchErrorMode::Abort;
        *statement_error_completion_pending = false;
        *failed_statement_done_pending = false;
        row_set_errors.clear();
        *row_set_error_tokens = 0;
        *row_set_error_bytes = 0;
        *last_result_row_count = None;
        return_values.clear();
        info_messages.clear();
        *next_diagnostic_ordinal = 0;
        *code_page_conversion_loss = false;
        prepared_param_encryption.clear();
        query_metadata_cache.clear();
        *describe_round_trips = 0;
        output_param_ceks.clear();
        output_names_by_ordinal.clear();
        *last_return_status = ReturnStatus::NotReceived;
        *current_result_set_has_been_read_till_end = false;
        *current_result_ended_with_done_in_proc = false;
        *current_command_ce_setting =
            crate::connection::client_context::ExecutionColumnEncryptionSetting::default();
        *pending_capture = None;
        *pending_prepared_param_encryption = None;
        *next_statement_id = 0;
        prepared_handles.clear();
        *remaining_request_timeout = None;
        *cancel_handle = None;
        *interrupted_read_settled = false;
        *transaction_response_pending = false;
        *discarding_response = false;
        debug_assert!(empty_metadata.is_empty());
        *active_row_read_state = ActiveRowReadState::Idle;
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
        self.mars_state.as_ref().and_then(|s| s.synced_env_version)
    }

    pub(crate) fn set_mars_synced_env_version(&mut self, version: Option<u64>) {
        if let Some(state) = self.mars_state.as_mut() {
            state.synced_env_version = version;
        }
    }
}

impl TdsClient {
    #[cfg(test)]
    pub(crate) fn mars_request_interval_for_test(&self) -> Option<RequestInterval> {
        self.mars_state
            .as_ref()
            .and_then(|state| state.request_interval)
    }

    #[cfg(test)]
    pub(crate) fn has_mars_backlink_for_test(&self) -> bool {
        self.mars.is_some()
    }

    #[cfg(test)]
    pub(crate) fn dirty_fields_for_mars_cache_test(&mut self) {
        self.shared_server_spid = Some(TdsServerSpid::default());
        self.reset_state = ResetAckState::Armed(ResetConnectionMode::Reset);
        self.current_metadata = Some(Arc::new(ColMetadataToken::default()));
        self.count_map.insert(CurrentCommand::Select, 3);
        self.requests_admitted = 7;
        self.probe_found_dead = true;
        self.last_rows_affected = 42;
        self.dml_result_counts.push(9);
        self.batch_error_mode = BatchErrorMode::Continue;
        self.statement_error_completion_pending = true;
        self.failed_statement_done_pending = true;
        self.row_set_error_tokens = 2;
        self.row_set_error_bytes = 64;
        self.last_result_row_count = Some(12);
        self.info_messages.push(SqlInfoMessage {
            diagnostic_ordinal: 1,
            parameter_set: None,
            message: "info".to_string(),
            state: 1,
            class: 0,
            number: 50000,
            server_name: None,
            proc_name: None,
            line_number: Some(1),
        });
        self.next_diagnostic_ordinal = 5;
        self.code_page_conversion_loss = true;
        self.prepared_param_encryption.insert(
            StatementId::from_raw_for_test(1),
            Arc::new(
                crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult::default(),
            ),
        );
        self.query_metadata_cache.insert(
            crate::security::query_metadata_cache::QueryMetadataCache::key("db", "SELECT 1"),
            Arc::new(
                crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult::default(),
            ),
        );
        self.describe_round_trips = 4;
        self.output_param_ceks.insert(
            "P".to_string(),
            Arc::new(zeroize::Zeroizing::new(vec![1, 2, 3])),
        );
        self.output_names_by_ordinal
            .push((0, ParameterName::from("@p")));
        self.last_return_status = ReturnStatus::Received(11);
        self.current_result_set_has_been_read_till_end = true;
        self.current_result_ended_with_done_in_proc = true;
        self.current_command_ce_setting = ExecutionColumnEncryptionSetting::Disabled;
        self.pending_capture = Some(StatementId::from_raw_for_test(2));
        self.pending_prepared_param_encryption = Some(Arc::new(
            crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult::default(),
        ));
        self.next_statement_id = 9;
        self.prepared_handles
            .insert(StatementId::from_raw_for_test(1), 100);
        self.remaining_request_timeout = Some(Duration::from_secs(3));
        self.cancel_handle = Some(CancelHandle::new());
        self.interrupted_read_settled = true;
        self.transaction_response_pending = true;
        self.discarding_response = true;
        self.row_already_positioned = true;
        self.parked_token = Some(Box::new(Tokens::Done(DoneToken {
            status: DoneStatus::empty(),
            cur_cmd: CurrentCommand::None,
            row_count: 0,
        })));
        self.reconnect_elapsed_for_test = Some(Duration::from_millis(5));
        self.execution_context.set_transaction_descriptor(0x55);
        self.execution_context.set_has_open_batch(true);
        if let Some(state) = self.mars_state.as_mut() {
            state.reset_acked = true;
            state.reset_withdrawn = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn assert_clean_after_prepare_for_mars_cache(&mut self) {
        assert!(self.shared_server_spid.is_none());
        assert!(self.mars.is_none());
        assert_eq!(self.execution_context.get_transaction_descriptor(), 0);
        assert!(!self.execution_context.has_open_batch());
        assert_eq!(self.reset_state, ResetAckState::Idle);
        assert!(self.current_metadata.is_none());
        assert!(self.current_data_classification.is_none());
        assert!(self.current_decryptor.is_none());
        assert!(self.buffered_row_support.is_none());
        assert!(self.count_map.is_empty());
        assert_eq!(self.requests_admitted, 0);
        assert!(!self.probe_found_dead);
        assert_eq!(self.last_rows_affected, -1);
        assert!(self.dml_result_counts.is_empty());
        assert!(self.prepared_batch.is_none());
        assert_eq!(self.batch_error_mode, BatchErrorMode::Abort);
        assert!(!self.statement_error_completion_pending);
        assert!(!self.failed_statement_done_pending);
        assert!(self.row_set_errors.is_empty());
        assert_eq!(self.row_set_error_tokens, 0);
        assert_eq!(self.row_set_error_bytes, 0);
        assert!(self.last_result_row_count.is_none());
        assert!(self.return_values.is_empty());
        assert!(self.info_messages.is_empty());
        assert_eq!(self.next_diagnostic_ordinal, 0);
        assert!(!self.code_page_conversion_loss);
        assert!(self.prepared_param_encryption.is_empty());
        assert!(
            self.query_metadata_cache
                .get(
                    &crate::security::query_metadata_cache::QueryMetadataCache::key(
                        "db", "SELECT 1"
                    )
                )
                .is_none()
        );
        assert_eq!(self.describe_round_trips, 0);
        assert!(self.output_param_ceks.is_empty());
        assert!(self.output_names_by_ordinal.is_empty());
        assert_eq!(self.last_return_status, ReturnStatus::NotReceived);
        assert!(!self.current_result_set_has_been_read_till_end);
        assert!(!self.current_result_ended_with_done_in_proc);
        assert_eq!(
            self.current_command_ce_setting,
            ExecutionColumnEncryptionSetting::default()
        );
        assert!(self.pending_capture.is_none());
        assert!(self.pending_prepared_param_encryption.is_none());
        assert_eq!(self.next_statement_id, 0);
        assert!(self.prepared_handles.is_empty());
        assert!(self.remaining_request_timeout.is_none());
        assert!(self.cancel_handle.is_none());
        assert!(!self.interrupted_read_settled);
        assert!(!self.transaction_response_pending);
        assert!(!self.discarding_response);
        assert!(matches!(
            self.active_row_read_state,
            ActiveRowReadState::Idle
        ));
        assert!(!self.row_already_positioned);
        assert!(self.parked_token.is_none());
        assert!(self.reconnect_elapsed_for_test.is_none());
        assert!(matches!(
            self.streamed_write_state,
            StreamedWriteState::Idle
        ));
        let state = self.mars_state.as_ref().expect("child mars state");
        assert!(state.is_child_session);
        assert!(!state.reset_acked);
        assert!(!state.reset_withdrawn);
        assert!(state.request_interval.is_none());
        assert!(state.synced_env_version.is_none());
    }

    #[cfg(test)]
    pub(crate) fn set_mars_dirty_clause_for_test(&mut self, clause: &str) {
        match clause {
            "not_child" => {
                if let Some(state) = self.mars_state.as_mut() {
                    state.is_child_session = false;
                }
            }
            "open_batch" => self.execution_context.set_has_open_batch(true),
            "active_row" => {
                self.active_row_read_state =
                    ActiveRowReadState::RowPaused(Box::new(RowPauseState {
                        next_column_index: 0,
                        metadata: Arc::new(ColMetadataToken::default()),
                        nbc_null_bitmap: None,
                        decryptor: None,
                    }));
            }
            "parked_token" => {
                self.parked_token = Some(Box::new(Tokens::Done(DoneToken {
                    status: DoneStatus::empty(),
                    cur_cmd: CurrentCommand::None,
                    row_count: 0,
                })));
            }
            "statement_error_completion_pending" => {
                self.statement_error_completion_pending = true;
            }
            "failed_statement_done_pending" => {
                self.failed_statement_done_pending = true;
            }
            "transaction_response_pending" => {
                self.transaction_response_pending = true;
            }
            "probe_found_dead" => {
                self.probe_found_dead = true;
            }
            "reset_awaiting_ack" => {
                self.reset_state = ResetAckState::AwaitingAck;
            }
            "reset_armed" => {
                self.reset_state = ResetAckState::Armed(ResetConnectionMode::Reset);
            }
            other => panic!("unknown dirty clause: {other}"),
        }
    }

    #[cfg(test)]
    pub(crate) async fn test_withdraw_partial_reset_message(&mut self) -> bool {
        self.test_withdraw_partial_reset_message_with_deadline(None)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn test_withdraw_partial_reset_message_with_deadline(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> bool {
        let mut pw =
            PacketWriter::new(PacketType::SqlBatch, self.transport.as_writer(), None, None);
        pw.write_async(&[0u8; 4096]).await.unwrap();
        let suspended = pw.suspend();
        self.test_withdraw_suspended_with_deadline(suspended, deadline)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn test_withdraw_suspended_with_deadline(
        &mut self,
        suspended: crate::io::packet_writer::SuspendedMessage,
        deadline: Option<tokio::time::Instant>,
    ) -> bool {
        matches!(
            self.withdraw_sent_message_with_deadline(suspended, deadline)
                .await,
            Withdrawal::Done
        )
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
            Box::pin(reconnect_with_policy(
                client_context,
                &snapshot,
                timeout,
                cancel_handle,
            ))
            .await?;

        // Validate reconnection properties match original
        if let Err(validation_err) = self.recovery_context.validate_reconnection(&new_settings) {
            // msodbcsql's Recover calls OnFatalError here, but not
            // on retry exhaustion. Never try another replacement.
            self.recovery_context.validation_failed = true;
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
        mut transport: AnyTransport,
        settings: NegotiatedSettings,
        execution_context: ExecutionContext,
        info_messages: Vec<SqlInfoMessage>,
        session_state_tokens: &[crate::token::tokens::SessionStateToken],
    ) -> TdsResult<()> {
        if let Some(spid) = &self.shared_server_spid {
            transport.publish_session_spid(spid);
        }
        self.transport = transport;
        self.probe_found_dead = false;
        self.start_response_clock();
        let database_changes = self.negotiated_settings.database_change_count;
        let case_sensitive_collation_seen = self.negotiated_settings.case_sensitive_collation_seen;
        self.negotiated_settings = settings;
        // A recovered session is a *different* session — new login, so the
        // security context, impersonation and temp tables of the old one are
        // gone — but the settings block was built fresh and starts its count at
        // zero. Carry the old count forward and advance it, so per-database
        // caches cannot match across the reconnect. Without this the counter
        // moves backwards and an entry cached before the blip can match after
        // it, which is the one direction that is unsafe.
        self.negotiated_settings.database_change_count = database_changes.wrapping_add(1);
        // msodbcsql keeps its case-sensitivity flags on the connection across a
        // recovery, so a session that saw a case-sensitive collation still does.
        self.negotiated_settings.case_sensitive_collation_seen |= case_sensitive_collation_seen;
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
    }

    /// Confirms a reset and reconciles client state with the reset server session.
    ///
    /// `prepare_reset_connection` performs the same invalidation at arm time so
    /// the carrying request cannot use stale state. Repeating it here is
    /// intentional: this is the protocol-level transition shared by every token
    /// processing path, including resets not coordinated by the ODBC checkout
    /// flow.
    ///
    /// Only clears `reset_state` once the armed request has actually dispatched
    /// (`AwaitingAck`) and this token is not from a pre-stamp stale SMP reply;
    /// a stale `ResetConnection` ENVCHANGE arriving while still `Armed` (or
    /// pre-stamp) leaves the pending reset arm intact for the next request.
    fn on_reset_connection_ack(&mut self) {
        let pre_stamp = self.transport.as_writer_ref().is_pre_stamp_response();
        self.on_reset_connection_ack_with_origin(pre_stamp);
    }

    fn on_reset_connection_ack_with_origin(&mut self, pre_stamp: bool) {
        if matches!(self.reset_state, ResetAckState::AwaitingAck) && !pre_stamp {
            self.reset_state = ResetAckState::Idle;
            if let Some(state) = self.mars_state.as_mut() {
                state.reset_acked = true;
                // The reset carrier's reply is verified; clear inbound carrier
                // history and detach transport carrier tracking so a subsequent
                // request on this checkout refused by clean peer `FIN` is not
                // poisoned by Request 1's clean response bytes.
                state.disposition.clear_inbound_for_clean_withdrawal();
            }
            if let Some(net) = self.transport.as_network_mut() {
                net.set_carrier_disposition(None);
            }
        }
        self.recovery_context.session_state_table.reset();
        self.clear_session_bound_caches();
        self.negotiated_settings.restore_login_defaults();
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
        let pre_stamp = self.transport.as_writer_ref().is_pre_stamp_response();
        self.observe_response_token_with_origin(token, pre_stamp)
    }

    /// As [`Self::observe_response_token`], using a pre-captured `pre_stamp`
    /// origin (used when replaying retained `AttentionSettlement` tokens after
    /// `note_attention_acknowledged` has already cleared the live transport flag).
    fn observe_response_token_with_origin(
        &mut self,
        token: &Tokens,
        pre_stamp: bool,
    ) -> TdsResult<()> {
        // Tokens parsed from a pre-stamp SMP response were dequeued while an
        // outbound frame was still queued unstamped and cannot belong to that
        // request's reply; skip verification in every reset phase (`Armed` and
        // `AwaitingAck`).
        if pre_stamp {
            return Ok(());
        }

        if matches!(self.reset_state, ResetAckState::Armed(_))
            && self.transport.as_writer().take_settled_reset_dispatched() == Some(true)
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
        let Some(carried) = self.transport.as_writer().take_settled_reset_dispatched() else {
            // A queued SMP RESETCONNECTION frame is still pending wire stamping:
            // preserve both the client's armed state and the transport's refusal
            // handle until the driver definitively stamps or refuses it.
            return;
        };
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
        self.reset_state != ResetAckState::Idle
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
            self.transport.mark_connection_broken();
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

    /// Marks the transport known-dead when `token` is a DONE carrying
    /// `DONE_SRVERROR`. MS-TDS 2.2.7.6 reserves that flag for a severe error, and
    /// SqlClient (`TdsParser.TryProcessDone`) reports it as a fatal-class error
    /// whether or not an ERROR token came first, because the server breaks the
    /// session. SqlClient skips that on its attention and reader-close drains;
    /// every reader here retires anyway (see `docs/protocols/spec-ambiguities.md`,
    /// MS-TDS 2.2.7.6). A preceding severity-16 ERROR would otherwise leave a
    /// broken session eligible for pool reuse.
    fn retire_on_server_error_done(&mut self, token: &Tokens) {
        if let Tokens::Done(done) | Tokens::DoneProc(done) | Tokens::DoneInProc(done) = token
            && done.status.contains(DoneStatus::SERVER_ERROR)
        {
            warn!(
                token = Self::token_variant_name(token),
                "DONE_SRVERROR received; marking connection dead"
            );
            self.transport.mark_connection_broken();
        }
    }

    /// Returns the current database collation.
    ///
    /// If the collation changed after login (via an ENVCHANGE token), the
    /// updated value is returned; otherwise the collation negotiated at login.
    pub fn get_collation(&self) -> SqlCollation {
        self.negotiated_settings.database_collation
    }

    /// Returns the name of the database the connection is currently using.
    ///
    /// Reflects any change made after login (e.g. a `USE` statement, surfaced
    /// via an ENVCHANGE token); otherwise the database negotiated at login.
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
        self.negotiated_settings.database_change_count
    }

    /// Returns `true` once any database collation this session reported, at
    /// login or on a later database change, compared identifiers
    /// case-sensitively. Never reverts for the life of the session, matching
    /// msodbcsql's `SQL_IDENTIFIER_CASE` (`sqlctokn.cpp:2994-2998`).
    pub fn case_sensitive_collation_seen(&self) -> bool {
        self.negotiated_settings.case_sensitive_collation_seen
    }

    /// Returns the language the connection is currently using.
    ///
    /// Reflects any change made after login (e.g. `SET LANGUAGE`, surfaced via
    /// an ENVCHANGE token); otherwise the language negotiated at login.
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
        let mut context = self.recovery_context.client_context.as_deref()?.clone();
        context
            .database
            .clone_from(&self.negotiated_settings.database);
        context.connect_retry_count = 0;
        context.connection_trace = None;
        Some(context)
    }

    /// Network policy captured before this connection's first transport attempt.
    pub fn multi_subnet_failover_policy(
        &self,
    ) -> Option<super::multi_subnet_failover::MultiSubnetFailoverPolicy> {
        self.recovery_context
            .client_context
            .as_deref()?
            .multi_subnet_failover_policy()
    }

    /// Returns the negotiated TDS packet size, in bytes.
    ///
    /// The packet size is fixed for the lifetime of the connection (the server
    /// rejects mid-session packet-size changes), so this always reflects the
    /// value negotiated at login.
    pub fn packet_size(&self) -> u32 {
        self.negotiated_settings.session_settings.packet_size
    }

    /// Returns whether application traffic remains encrypted after login.
    pub fn is_encrypted(&self) -> bool {
        matches!(
            self.transport.as_writer_ref().get_encryption_setting(),
            NegotiatedEncryptionSetting::Mandatory | NegotiatedEncryptionSetting::Strict
        )
    }

    /// Returns the SQL Server version reported in the `LOGINACK` token, if the
    /// server sent one during login.
    pub fn server_version(&self) -> Option<crate::core::Version> {
        self.negotiated_settings.login_ack_server_version
    }

    /// Returns the instance name the server reported for itself during login
    /// (`@@SERVERNAME`), which is not necessarily the host the client dialled.
    pub fn server_reported_name(&self) -> Option<&str> {
        self.negotiated_settings.server_reported_name.as_deref()
    }

    /// The GUID sent in PRELOGIN for the current physical connection.
    /// Changes after transparent recovery, but not after a pool reset.
    pub fn client_connection_id(&self) -> uuid::Uuid {
        self.negotiated_settings.client_connection_id
    }

    /// Shares the cached SPID so it can be read while another operation owns
    /// the client. A successful transparent reconnect updates the same view.
    pub fn share_server_spid(&mut self) -> TdsServerSpid {
        self.shared_server_spid
            .get_or_insert_with(|| {
                let spid = TdsServerSpid::default();
                self.transport.publish_session_spid(&spid);
                spid
            })
            .clone()
    }

    /// Returns the character-set name the server sent in the login
    /// `CHARACTER_SET` `ENVCHANGE`, if any. Modern servers report a
    /// `SQL_COLLATION` change instead and send no character-set name, so this is
    /// commonly `None`.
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
    /// in-flight protocol data. It also reports `true` when a transaction
    /// request's future was dropped before its response was fully read.
    ///
    /// A `true` result means the connection is definitively dead. A `false`
    /// result means it has not been observed dead — it may still have failed
    /// silently while idle. That case is handled transparently by idle
    /// connection resiliency, which detects and recovers a dead connection on
    /// the next operation. This makes the method suitable for connection pools
    /// that want a cheap, always-safe liveness check before handing out a
    /// connection.
    pub fn is_connection_dead(&self) -> bool {
        self.transport.connection_known_dead() || self.transaction_response_pending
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

    pub(crate) fn get_current_metadata(&self) -> Option<&ColMetadataToken> {
        self.current_metadata.as_deref()
    }

    /// Data Classification version the server enabled at login, or `None` when
    /// it was not requested or the server declined it. Result sets carry
    /// classification only when this is `Some`.
    pub fn negotiated_data_classification_version(&self) -> Option<DataClassificationVersion> {
        self.negotiated_settings
            .session_settings
            .data_classification_version()
    }

    /// Native JSON version enabled for the current physical session.
    /// `None` means the server omitted the acknowledgement or returned version
    /// zero. Routing and session recovery replace this with the new login's value.
    pub fn negotiated_json_version(&self) -> Option<u8> {
        self.negotiated_settings.session_settings.json_version()
    }

    /// Moves the current result set's description out, for a request whose
    /// session client is handed back.
    // Consumed by MARS request result-set retention in a follow-up PR (#953).
    #[allow(dead_code)]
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
        self.negotiated_settings.vector_version()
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
    /// - the connection is found dead: known dead, or dead by a non-blocking
    ///   poll that [`ClientContext::liveness_check_interval`] can skip right
    ///   after a response (see `connection_found_dead`).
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
    /// open transaction), [`Error::SessionRecoveryDisabled`](crate::error::Error::SessionRecoveryDisabled)
    /// after a prior validation failure, and propagates any error raised by the underlying
    /// `reconnect()` attempt (including a timed-out or cancelled reconnect).
    pub(crate) async fn check_and_reconnect(
        &mut self,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Duration> {
        self.check_connection(timeout_sec, cancel_handle, true, None)
            .await
    }

    /// Session recovery was negotiated and the server allows a retry: the part
    /// of the pre-send connection check that decides whether a dead connection
    /// is recovered or refused. Shared with
    /// [`reuses_prepared`](Self::reuses_prepared) so the two cannot drift.
    pub(crate) fn recovery_allowed(&self) -> bool {
        self.recovery_context.session_recovery_negotiated
            && self
                .recovery_context
                .client_context
                .as_ref()
                .is_some_and(|context| context.connect_retry_count > 0)
    }

    fn bulk_copy_time_remaining(deadline: Option<Instant>) -> TdsResult<Option<Duration>> {
        let Some(deadline) = deadline else {
            return Ok(None);
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now().into_std());
        if remaining.is_zero() {
            return Err(crate::error::Error::TimeoutError(
                crate::error::TimeoutErrorType::String("bulk copy timeout exhausted".to_string()),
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
        self.settle_abandoned_transaction_response();
        // Same reasoning: a cursor RPC after a `Continue` batch must not inherit
        // that batch's error mode.
        self.reset_statement_walk_state();

        #[cfg(test)]
        if let Some(elapsed) = self.reconnect_elapsed_for_test.take() {
            return Ok(self.admit(elapsed));
        }

        // A cached dead verdict is authoritative. Without this gate, callers
        // with recovery disabled (including intentionally closed clients and
        // clients retired after protocol desynchronization) would fall through
        // and write another request to the unusable transport.
        let recovery_enabled = allow_recovery && self.recovery_allowed();
        let known_dead = self.transport.connection_known_dead();
        if known_dead && !recovery_enabled {
            return Err(crate::error::Error::ConnectionClosed(
                "Connection is dead and session recovery is unavailable".to_string(),
            ));
        }

        if !recovery_enabled {
            return Ok(self.admit(Duration::ZERO));
        }

        if !self.connection_found_dead() {
            return Ok(self.admit(Duration::ZERO));
        }

        // Connection is dead. Check if recovery is possible.
        if !self
            .recovery_context
            .is_recovery_possible(&self.execution_context)
        {
            if self.recovery_context.validation_failed {
                return Err(crate::error::Error::SessionRecoveryDisabled);
            }
            return Err(crate::error::Error::ConnectionClosed(
                "Connection is dead and session state does not allow recovery".to_string(),
            ));
        }

        // Allocate only after detecting a dead connection, keeping recovery
        // timing and login state out of the ordinary command future.
        Box::pin(self.reconnect_for_command(timeout_sec, cancel_handle, operation_deadline)).await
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
        // A reconnect can finish in the same poll that observes cancellation;
        // the recovered session stays usable, but this request is not sent.
        if cancel_handle.is_some_and(|handle| handle.cancel_token.is_cancelled()) {
            return Err(crate::error::Error::OperationCancelledError(
                "Request was cancelled before it was sent".to_string(),
            ));
        }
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
        self.check_and_reconnect(timeout_sec, cancel_handle).await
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
    declaration: Option<Box<[ParameterName]>>,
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

    fn materialize(&mut self, id: StatementId, declaration: Box<[ParameterName]>) {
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
fn declared_names<'p>(values: impl IntoIterator<Item = &'p RpcParameter>) -> Box<[ParameterName]> {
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
