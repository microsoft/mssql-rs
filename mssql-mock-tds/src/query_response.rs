// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Query response definitions for the mock TDS server

use bytes::{BufMut, BytesMut};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// SQL data types supported by the mock server
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDataType {
    /// TinyInt - 1 byte integer (0-255)
    TinyInt,
    /// SmallInt - 2 byte integer
    SmallInt,
    /// Int - 4 byte integer
    Int,
    /// BigInt - 8 byte integer
    BigInt,
    /// NVarChar - UTF16 string
    NVarChar,
    /// NVarChar(MAX) with caller-chosen PLP chunk boundaries.
    NVarCharMax,
    /// VarChar(MAX) with caller-chosen PLP chunk boundaries and column collation.
    VarCharMax,
    /// VarBinary(MAX) with caller-chosen PLP chunk boundaries.
    VarBinaryMax,
    /// Native JSON with UTF-8 PLP chunks and no collation in TYPE_INFO.
    Json,
}

impl SqlDataType {
    /// Get the TDS type code for this data type
    pub fn tds_type_code(&self) -> u8 {
        match self {
            SqlDataType::TinyInt => 0x26,  // IntN with length 1
            SqlDataType::SmallInt => 0x26, // IntN with length 2
            SqlDataType::Int => 0x26,      // IntN with length 4
            SqlDataType::BigInt => 0x26,   // IntN with length 8
            SqlDataType::NVarChar | SqlDataType::NVarCharMax => 0xE7, // NVarCharType
            SqlDataType::VarCharMax => 0xA7,
            SqlDataType::VarBinaryMax => 0xA5,
            SqlDataType::Json => 0xF4,
        }
    }

    /// Get the length byte for this data type (used in ColMetadata)
    pub fn max_length(&self) -> u8 {
        match self {
            SqlDataType::TinyInt => 1,
            SqlDataType::SmallInt => 2,
            SqlDataType::Int => 4,
            SqlDataType::BigInt => 8,
            SqlDataType::NVarChar | SqlDataType::NVarCharMax => 255, // Handled specially
            SqlDataType::VarCharMax | SqlDataType::VarBinaryMax | SqlDataType::Json => 255,
        }
    }
}

/// A column value that can be serialized
#[derive(Debug, Clone)]
pub enum ColumnValue {
    TinyInt(u8),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    NVarChar(String),
    /// Nonempty wire chunks of raw UTF-16 units, including malformed sequences.
    NVarCharMax(Vec<Vec<u16>>),
    /// SQL_PLP_NULL for an nvarchar(max) column, without a chunk terminator.
    NVarCharMaxNull,
    /// Nonempty chunks of bytes encoded in the column's collation.
    VarCharMax(Vec<Vec<u8>>),
    /// Nonempty chunks of opaque bytes.
    VarBinaryMax(Vec<Vec<u8>>),
    /// Native JSON UTF-8 bytes with caller-chosen PLP boundaries.
    Json(Vec<Vec<u8>>),
    JsonNull,
    Null,
}

impl ColumnValue {
    /// Get the SQL data type for this value
    pub fn data_type(&self) -> SqlDataType {
        match self {
            ColumnValue::TinyInt(_) => SqlDataType::TinyInt,
            ColumnValue::SmallInt(_) => SqlDataType::SmallInt,
            ColumnValue::Int(_) => SqlDataType::Int,
            ColumnValue::BigInt(_) => SqlDataType::BigInt,
            ColumnValue::NVarChar(_) => SqlDataType::NVarChar,
            ColumnValue::NVarCharMax(_) | ColumnValue::NVarCharMaxNull => SqlDataType::NVarCharMax,
            ColumnValue::VarCharMax(_) => SqlDataType::VarCharMax,
            ColumnValue::VarBinaryMax(_) => SqlDataType::VarBinaryMax,
            ColumnValue::Json(_) | ColumnValue::JsonNull => SqlDataType::Json,
            ColumnValue::Null => SqlDataType::Int, // Default to Int for NULL
        }
    }

    /// Write this value to a buffer for a Row token
    pub fn write_to_buffer(&self, buf: &mut BytesMut) {
        match self {
            ColumnValue::TinyInt(v) => {
                buf.put_u8(1); // Length indicator
                buf.put_u8(*v);
            }
            ColumnValue::SmallInt(v) => {
                buf.put_u8(2); // Length indicator
                buf.put_i16_le(*v);
            }
            ColumnValue::Int(v) => {
                buf.put_u8(4); // Length indicator
                buf.put_i32_le(*v);
            }
            ColumnValue::BigInt(v) => {
                buf.put_u8(8); // Length indicator
                buf.put_i64_le(*v);
            }
            ColumnValue::NVarChar(v) => {
                // MS-TDS 2.2.5.4.3: COLMETADATA declares bounded NVARCHAR with
                // MAX_BOUNDED_STRING_BYTES (8,000 bytes / 4,000 UTF-16 units);
                // larger values must use NVarCharMax (PLP).
                let byte_len = v
                    .encode_utf16()
                    .count()
                    .checked_mul(2)
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|&n| n <= crate::protocol::MAX_BOUNDED_STRING_BYTES)
                    .expect(
                        "NVarChar value exceeds bounded NVARCHAR limit of 8,000 bytes \
                         (4,000 UTF-16 code units); use NVarCharMax for larger values",
                    );
                buf.put_u16_le(byte_len);
                for unit in v.encode_utf16() {
                    buf.put_u16_le(unit);
                }
            }
            ColumnValue::NVarCharMax(chunks) => {
                let total: u64 = chunks.iter().map(|chunk| chunk.len() as u64 * 2).sum();
                buf.put_u64_le(total);
                for chunk in chunks {
                    assert!(!chunk.is_empty(), "an empty PLP chunk ends the value");
                    buf.put_u32_le(
                        chunk
                            .len()
                            .checked_mul(2)
                            .and_then(|n| u32::try_from(n).ok())
                            .expect("PLP chunk length"),
                    );
                    for unit in chunk {
                        buf.put_u16_le(*unit);
                    }
                }
                buf.put_u32_le(0);
            }
            ColumnValue::NVarCharMaxNull | ColumnValue::JsonNull => buf.put_u64_le(u64::MAX),
            ColumnValue::VarCharMax(chunks)
            | ColumnValue::VarBinaryMax(chunks)
            | ColumnValue::Json(chunks) => {
                let total: u64 = chunks.iter().map(|chunk| chunk.len() as u64).sum();
                buf.put_u64_le(total);
                for chunk in chunks {
                    assert!(!chunk.is_empty(), "an empty PLP chunk ends the value");
                    buf.put_u32_le(chunk.len().try_into().expect("PLP chunk length"));
                    buf.put_slice(chunk);
                }
                buf.put_u32_le(0);
            }
            ColumnValue::Null => {
                buf.put_u8(0); // Length 0 means NULL for IntN
            }
        }
    }
}

/// A column definition in a result set
#[derive(Debug, Clone)]
pub struct ColumnDefinition {
    pub name: String,
    pub data_type: SqlDataType,
    /// TDS collation bytes for string columns; ignored for other types.
    pub collation: [u8; 5],
}

impl ColumnDefinition {
    /// Create a new column definition
    pub fn new(name: impl Into<String>, data_type: SqlDataType) -> Self {
        Self {
            name: name.into(),
            data_type,
            collation: crate::protocol::DEFAULT_COLLATION,
        }
    }
}

/// A row of data
#[derive(Debug, Clone)]
pub struct Row {
    pub values: Vec<ColumnValue>,
}

impl Row {
    /// Create a new row
    pub fn new(values: Vec<ColumnValue>) -> Self {
        Self { values }
    }
}

/// An informational message injected into the result stream.
///
/// Fabric DW injects these between ColMetadata and Row tokens with tracing
/// metadata (Statement ID, Query hash, Distributed request ID).
#[derive(Debug, Clone)]
pub struct InfoMessage {
    pub number: u32,
    pub state: u8,
    pub severity: u8,
    pub message: String,
    pub server_name: String,
    pub proc_name: String,
    pub line_number: u32,
}

impl InfoMessage {
    pub fn new(number: u32, severity: u8, message: impl Into<String>) -> Self {
        Self {
            number,
            state: 1,
            severity,
            message: message.into(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 0,
        }
    }
}

/// A server error injected ahead of a result set in the same batch.
///
/// Models a statement-scoped failure (for example `RAISERROR(...); SELECT ...`)
/// where an ERROR token and its DONE (carrying the MORE flag) precede the
/// row-returning statement. Used to reproduce go-mssqldb #410.
#[derive(Debug, Clone)]
pub struct LeadingError {
    pub number: u32,
    pub severity: u8,
    pub message: String,
}

impl LeadingError {
    pub fn new(number: u32, severity: u8, message: impl Into<String>) -> Self {
        Self {
            number,
            severity,
            message: message.into(),
        }
    }
}

/// A server error that ends the batch immediately, with no result set at all.
///
/// Models a statement failing outright before producing a row set — for
/// example SQL Server error 1222 ("Lock request time out period exceeded") on
/// a `SELECT` blocked behind another session's lock. Unlike [`LeadingError`],
/// no ColMetadata/Row/DONE follows: the ERROR token's DONE is itself terminal.
#[derive(Debug, Clone)]
pub struct TerminalError {
    pub number: u32,
    pub severity: u8,
    pub message: String,
}

impl TerminalError {
    pub fn new(number: u32, severity: u8, message: impl Into<String>) -> Self {
        Self {
            number,
            severity,
            message: message.into(),
        }
    }
}

/// A complete query response definition
#[derive(Debug, Clone)]
pub struct QueryResponse {
    pub columns: Vec<ColumnDefinition>,
    pub rows: Vec<Row>,
    pub info_tokens: Vec<InfoMessage>,
    /// An error emitted (with a DONE MORE token) before the result set, so the
    /// server keeps streaming the row set after a statement-scoped error.
    pub leading_error: Option<LeadingError>,
    /// An error that ends the batch immediately, in place of `columns`/`rows`.
    /// Takes precedence over `leading_error` when both are set.
    pub terminal_error: Option<TerminalError>,
    /// Artificial delay before the server sends this response, simulating a
    /// slow-to-resolve statement (e.g. blocked on a server-side lock).
    pub delay: Option<Duration>,
}

impl QueryResponse {
    /// Create a new query response
    pub fn new(columns: Vec<ColumnDefinition>, rows: Vec<Row>) -> Self {
        Self {
            columns,
            rows,
            info_tokens: Vec::new(),
            leading_error: None,
            terminal_error: None,
            delay: None,
        }
    }

    pub fn with_info_tokens(mut self, info_tokens: Vec<InfoMessage>) -> Self {
        self.info_tokens = info_tokens;
        self
    }

    /// Prefix this response with a statement-scoped error whose DONE carries the
    /// MORE flag, so the row set that follows must still be drained.
    pub fn with_leading_error(mut self, leading_error: LeadingError) -> Self {
        self.leading_error = Some(leading_error);
        self
    }

    /// Replaces any result set with a single error that ends the batch, e.g.
    /// to model a blocked statement that fails with SQL Server error 1222.
    pub fn error_only(error: TerminalError) -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            info_tokens: Vec::new(),
            leading_error: None,
            terminal_error: Some(error),
            delay: None,
        }
    }

    /// Delays the server's response by `duration`, simulating a statement
    /// that blocks (e.g. on a row lock) before the server can answer it.
    pub fn with_delay(mut self, duration: Duration) -> Self {
        self.delay = Some(duration);
        self
    }

    /// Helper to create a response for SELECT 1
    pub fn select_one() -> Self {
        Self {
            columns: vec![ColumnDefinition::new("", SqlDataType::Int)],
            rows: vec![Row::new(vec![ColumnValue::Int(1)])],
            info_tokens: Vec::new(),
            leading_error: None,
            terminal_error: None,
            delay: None,
        }
    }

    /// Helper to create a response for SELECT CAST(1 AS BIGINT), 2, 3
    pub fn select_multiple_types() -> Self {
        Self {
            columns: vec![
                ColumnDefinition::new("", SqlDataType::BigInt),
                ColumnDefinition::new("", SqlDataType::Int),
                ColumnDefinition::new("", SqlDataType::Int),
            ],
            rows: vec![Row::new(vec![
                ColumnValue::BigInt(1),
                ColumnValue::Int(2),
                ColumnValue::Int(3),
            ])],
            info_tokens: Vec::new(),
            leading_error: None,
            terminal_error: None,
            delay: None,
        }
    }
}

/// A result set that follows a registered response's first result set; see
/// [`QueryRegistry::register_result_sets`].
#[derive(Debug, Clone)]
pub struct ResultSetResponse {
    pub response: QueryResponse,
    /// Raw DATACLASSIFICATION (`0xA3`) token bytes sent after this set's
    /// ColMetadata; empty for an unclassified set.
    pub data_classification: Vec<u8>,
}

impl ResultSetResponse {
    pub fn new(response: QueryResponse, data_classification: Vec<u8>) -> Self {
        Self {
            response,
            data_classification,
        }
    }
}

/// Reserved [`QueryRegistry`] key that delays the mock server's answer to a
/// TDS Transaction Manager `Begin` request (the implicit transaction begin an
/// autocommit-off connection issues before its first statement). Not a SQL
/// query, so it can never collide with a real registration; only its
/// [`QueryResponse::delay`] is consulted — its result-set/error fields are
/// ignored, since `Begin` always acknowledges with an `EnvChange` + `DONE`.
pub const TM_BEGIN_DELAY_KEY: &str = "__MOCK_TDS_TM_BEGIN_DELAY__";

/// Delays BEGIN's DONE after sending its transaction ENVCHANGE.
pub const TM_BEGIN_COMPLETION_DELAY_KEY: &str = "__MOCK_TDS_TM_BEGIN_COMPLETION_DELAY__";

/// Delays a transaction commit response, using only [`QueryResponse::delay`].
pub const TM_COMMIT_DELAY_KEY: &str = "__MOCK_TDS_TM_COMMIT_DELAY__";

/// Delays a transaction rollback response, using only [`QueryResponse::delay`].
pub const TM_ROLLBACK_DELAY_KEY: &str = "__MOCK_TDS_TM_ROLLBACK_DELAY__";

/// Makes a transaction commit fail with SQL Server's error 3902 instead of
/// committing; only the key's presence is consulted.
pub const TM_COMMIT_ERROR_KEY: &str = "__MOCK_TDS_TM_COMMIT_ERROR__";

/// Makes the mock server send the registered response's
/// [`QueryResponse::info_tokens`] ahead of every transaction manager response
/// (begin, commit, rollback, save), failed or not. Nothing else in the
/// registered response is consulted.
pub const TM_INFO_KEY: &str = "__MOCK_TDS_TM_INFO__";

/// Delays ATTENTION acknowledgement to exercise cancellation settlement limits.
pub const ATTENTION_DELAY_KEY: &str = "__MOCK_TDS_ATTENTION_DELAY__";
/// Reserved [`QueryRegistry`] key that delays the mock server's answer to an
/// RPC request that matched no specific registration.
///
/// RPC responses are matched by finding the longest registered (upper-cased)
/// query text inside the request body via
/// [`QueryRegistry::find_by_contained_utf16_text`], which works for
/// `sp_prepexec`-style calls that carry caller-controlled uppercase SQL. It
/// cannot address a call whose wire text the test does not choose — a catalog
/// procedure, `sp_datatype_info` or `sp_describe_undeclared_parameters` —
/// because the driver sends those proc names in lower case. This key delays
/// those instead, so a test can prove `SQL_ATTR_QUERY_TIMEOUT` bounds the RPC
/// itself rather than only the steps around it. Like [`TM_BEGIN_DELAY_KEY`],
/// only its [`QueryResponse::delay`] is consulted.
pub const RPC_DELAY_KEY: &str = "__MOCK_TDS_RPC_DELAY__";

/// Reserved [`QueryRegistry`] key that delays the mock server's answer to a
/// `Login7` request, stalling the login handshake. Registered after a client
/// has logged in, it stalls only later logins, such as a driver's secondary
/// connection. Like [`TM_BEGIN_DELAY_KEY`], only its [`QueryResponse::delay`]
/// is consulted.
pub const LOGIN_DELAY_KEY: &str = "__MOCK_TDS_LOGIN_DELAY__";

/// Registry of query responses
pub struct QueryRegistry {
    responses: HashMap<String, QueryResponse>,
    /// Info tokens emitted after a registered response's last row. Kept beside
    /// the response rather than inside it so `QueryResponse` stays
    /// literal-constructible by existing callers.
    trailing_info: HashMap<String, Vec<InfoMessage>>,
    /// Raw DATACLASSIFICATION (`0xA3`) token bytes sent after a registered
    /// response's ColMetadata. Kept beside the response for the same reason
    /// as `trailing_info`.
    data_classification: HashMap<String, Vec<u8>>,
    /// Result sets sent after a registered response's first one, in order.
    following_result_sets: HashMap<String, Vec<ResultSetResponse>>,
    /// Queries after whose response the server closes the connection.
    closing_queries: HashSet<String>,
    /// How long each listed SQL batch keeps running before its final DONE
    /// (see [`Self::stall_before_final_done`]).
    final_done_stalls: HashMap<String, Duration>,
    /// Queries after whose response the server closes their `[MC-SMP]` session.
    fin_queries: HashSet<String>,
    /// Database each listed SQL batch changes to (see [`Self::set_database_change`]).
    database_changes: HashMap<String, String>,
    /// Language each listed SQL batch changes to (see [`Self::set_language_change`]).
    language_changes: HashMap<String, String>,
    /// Rows each listed SQL batch reports as updated (see [`Self::set_update_count`]).
    update_counts: HashMap<String, u64>,
    /// Whether Login7's session-recovery request (feature `0x01`) is acknowledged.
    session_recovery: bool,
    /// Whether RESETCONNECTION requests receive their ENVCHANGE acknowledgement.
    reset_connection_ack: bool,
    data_classification_ack: DataClassificationAck,
    json_ack: Option<Vec<u8>>,
    login_collation: [u8; 5],
}

/// How the mock answers a Login7 that requests Data Classification (feature `0x09`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DataClassificationAck {
    /// Enable the requested version.
    #[default]
    Requested,
    /// Enable this version whatever was requested.
    Version(u8),
    /// Leave the feature out of FEATUREEXTACK.
    Omitted,
}

impl QueryRegistry {
    /// Create a new query registry with default responses
    pub fn new() -> Self {
        let mut registry = Self {
            responses: HashMap::new(),
            trailing_info: HashMap::new(),
            data_classification: HashMap::new(),
            following_result_sets: HashMap::new(),
            closing_queries: HashSet::new(),
            final_done_stalls: HashMap::new(),
            fin_queries: HashSet::new(),
            database_changes: HashMap::new(),
            language_changes: HashMap::new(),
            update_counts: HashMap::new(),
            session_recovery: false,
            reset_connection_ack: true,
            data_classification_ack: DataClassificationAck::default(),
            json_ack: None,
            login_collation: crate::protocol::DEFAULT_COLLATION,
        };

        // Add default responses
        registry.register("SELECT 1", QueryResponse::select_one());
        registry.register(
            "SELECT CAST(1 AS BIGINT), 2, 3",
            QueryResponse::select_multiple_types(),
        );

        registry
    }

    /// Register a query response
    ///
    /// Replaces any previous registration for `query`, including trailing info
    /// tokens set by [`register_with_trailing_info`](Self::register_with_trailing_info):
    /// leaving those behind would pair a new response with the old warnings.
    /// It also clears what [`close_connection_after`](Self::close_connection_after),
    /// [`stall_before_final_done`](Self::stall_before_final_done),
    /// [`set_database_change`](Self::set_database_change),
    /// [`set_language_change`](Self::set_language_change) and
    /// [`set_update_count`](Self::set_update_count) set for `query`, so call
    /// those after registering it.
    pub fn register(&mut self, query: impl Into<String>, response: QueryResponse) {
        let query = query.into().to_uppercase();
        self.responses.insert(query.clone(), response);
        self.trailing_info.remove(&query);
        self.data_classification.remove(&query);
        self.following_result_sets.remove(&query);
        self.closing_queries.remove(&query);
        self.final_done_stalls.remove(&query);
        self.fin_queries.remove(&query);
        self.database_changes.remove(&query);
        self.language_changes.remove(&query);
        self.update_counts.remove(&query);
    }

    /// Closes the connection after answering `query` (registered, update-count,
    /// or unregistered). Models a session killed between requests: the client
    /// finds the socket closed on its next command, which is what triggers
    /// session recovery. Applies to SQL batches only.
    pub fn close_connection_after(&mut self, query: impl Into<String>) {
        self.closing_queries.insert(query.into().to_uppercase());
    }

    /// Whether the connection closes after answering `query`.
    pub fn closes_connection_after(&self, query: &str) -> bool {
        self.closing_queries.contains(&query.to_uppercase())
    }

    /// Sends the answer to the SQL batch `query` up to its final DONE, then
    /// holds that DONE back for `duration`, as a batch still running on the
    /// server does. An answer that is only its final DONE sends nothing before
    /// it. An `Attention` arriving meanwhile ends the batch with
    /// `DONE_ATTN` instead, and a query also given
    /// [`close_connection_after`](Self::close_connection_after) then leaves the
    /// connection open. Applies to unencrypted SQL batches.
    pub fn stall_before_final_done(&mut self, query: impl Into<String>, duration: Duration) {
        self.final_done_stalls
            .insert(query.into().to_uppercase(), duration);
    }

    /// How long the final DONE of the answer to `query` is held back, if at all.
    pub fn final_done_stall(&self, query: &str) -> Option<Duration> {
        self.final_done_stalls.get(&query.to_uppercase()).copied()
    }

    /// Under MARS, closes the session that ran `query` with a server `FIN`
    /// (`MC-SMP 3.1.4.4`) once its response, and an ATTENTION's acknowledgment
    /// the session still owes, are sent. A query an ATTENTION cancels gets no
    /// `FIN`, and one also given
    /// [`close_connection_after`](Self::close_connection_after) closes the
    /// connection instead, with no `FIN` first. Applies to SQL batches.
    // Promoted to `pub` once W0-4 wires `MockTdsServer` SMP connections (Part of #953).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn fin_session_after(&mut self, query: impl Into<String>) {
        self.fin_queries.insert(query.into().to_uppercase());
    }

    /// Whether the session that ran `query` is closed after its response.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn fins_session_after(&self, query: &str) -> bool {
        self.fin_queries.contains(&query.to_uppercase())
    }

    /// Makes the answer to the SQL batch `query` start with a Database `ENVCHANGE`
    /// (`MS-TDS 2.2.7.9`) to `database`, as a batch running `USE database` does.
    ///
    /// # Panics
    ///
    /// Panics if `database` exceeds TDS `B_VARCHAR`'s 255 UTF-16 code-unit limit.
    pub fn set_database_change(&mut self, query: impl Into<String>, database: impl Into<String>) {
        let database = database.into();
        crate::protocol::assert_b_varchar_len(&database, "ENVCHANGE database");
        self.database_changes
            .insert(query.into().to_uppercase(), database);
    }

    /// The database the answer to `query` changes to, if any.
    pub fn database_change(&self, query: &str) -> Option<&str> {
        self.database_changes
            .get(&query.to_uppercase())
            .map(String::as_str)
    }

    /// Makes the answer to the SQL batch `query` start with a Language
    /// `ENVCHANGE` (`MS-TDS 2.2.7.9`) to `language`, as a batch running
    /// `SET LANGUAGE` does; it follows the Database `ENVCHANGE` when both are set.
    ///
    /// # Panics
    ///
    /// Panics if `language` exceeds TDS `B_VARCHAR`'s 255 UTF-16 code-unit limit.
    pub fn set_language_change(&mut self, query: impl Into<String>, language: impl Into<String>) {
        let language = language.into();
        crate::protocol::assert_b_varchar_len(&language, "ENVCHANGE language");
        self.language_changes
            .insert(query.into().to_uppercase(), language);
    }

    /// The language the answer to `query` changes to, if any.
    pub fn language_change(&self, query: &str) -> Option<&str> {
        self.language_changes
            .get(&query.to_uppercase())
            .map(String::as_str)
    }

    /// Answers the SQL batch `query` like a DML statement: no result set, only
    /// a final DONE reporting `rows` rows updated (see
    /// [`build_update_count_response`](crate::protocol::build_update_count_response)).
    /// Only [`QueryResponse::delay`] from a registered empty response
    /// (`QueryResponse::new(Vec::new(), Vec::new()).with_delay(...)`), plus
    /// [`close_connection_after`](Self::close_connection_after),
    /// [`set_database_change`](Self::set_database_change), and
    /// [`set_language_change`](Self::set_language_change), apply.
    ///
    /// # Panics
    ///
    /// Panics if `query` already has a registered response carrying columns,
    /// rows, info tokens, leading/terminal errors, data classification,
    /// following result sets, or trailing info.
    pub fn set_update_count(&mut self, query: impl Into<String>, rows: u64) {
        let query = query.into().to_uppercase();
        if let Some(response) = self.responses.get(&query) {
            assert!(
                response.columns.is_empty()
                    && response.rows.is_empty()
                    && response.info_tokens.is_empty()
                    && response.leading_error.is_none()
                    && response.terminal_error.is_none(),
                "set_update_count({query:?}) cannot be combined with a registered response \
                 carrying columns, rows, info tokens, or errors; register \
                 QueryResponse::new(Vec::new(), Vec::new()).with_delay(...) for a delay"
            );
        }
        assert!(
            self.data_classification
                .get(&query)
                .is_none_or(Vec::is_empty)
                && self
                    .following_result_sets
                    .get(&query)
                    .is_none_or(Vec::is_empty)
                && self.trailing_info.get(&query).is_none_or(Vec::is_empty),
            "set_update_count({query:?}) cannot be combined with data classification, \
             following result sets, or trailing info"
        );
        self.update_counts.insert(query, rows);
    }

    /// The rows the answer to `query` reports as updated, if set.
    pub fn update_count(&self, query: &str) -> Option<u64> {
        self.update_counts.get(&query.to_uppercase()).copied()
    }

    /// Acknowledge Login7's session-recovery request so clients can reconnect.
    /// Off by default, which leaves recovery unnegotiated.
    pub fn set_session_recovery(&mut self, enabled: bool) {
        self.session_recovery = enabled;
    }

    /// Whether Login7's session-recovery request is acknowledged.
    pub fn session_recovery(&self) -> bool {
        self.session_recovery
    }

    /// Acknowledge RESETCONNECTION requests. On by default, matching MS-TDS
    /// 2.2.3.1.2; set `false` to model a server that omits the acknowledgement.
    pub fn set_reset_connection_ack(&mut self, enabled: bool) {
        self.reset_connection_ack = enabled;
    }

    /// Whether RESETCONNECTION requests are acknowledged.
    pub fn reset_connection_ack(&self) -> bool {
        self.reset_connection_ack
    }

    /// Chooses the Data Classification acknowledgement for later logins,
    /// including reconnects.
    pub fn set_data_classification_ack(&mut self, ack: DataClassificationAck) {
        self.data_classification_ack = ack;
    }

    /// The Data Classification acknowledgement sent to the next login.
    pub fn data_classification_ack(&self) -> DataClassificationAck {
        self.data_classification_ack
    }

    /// JSON FEATUREEXTACK payload for subsequent logins, including reconnects.
    /// `None` omits the acknowledgement; arbitrary bytes allow malformed-ACK tests.
    pub fn set_json_ack(&mut self, payload: Option<Vec<u8>>) {
        self.json_ack = payload;
    }

    pub(crate) fn json_ack(&self) -> Option<&[u8]> {
        self.json_ack.as_deref()
    }

    /// Database collation, as five TDS collation bytes, that subsequent logins
    /// report, including reconnects. Defaults to
    /// [`DEFAULT_COLLATION`](crate::protocol::DEFAULT_COLLATION)
    /// (`SQL_Latin1_General_CP1_CI_AS`).
    pub fn set_login_collation(&mut self, collation: [u8; 5]) {
        self.login_collation = collation;
    }

    pub(crate) fn login_collation(&self) -> [u8; 5] {
        self.login_collation
    }

    /// Register a response of several result sets, each with optional raw
    /// DATACLASSIFICATION token bytes, sent in order with `DONE_MORE` between
    /// them. A set with a [`QueryResponse::terminal_error`] ends the response:
    /// the sets after it are not sent. Only the first set's `delay` and
    /// `leading_error` apply. Applies to both SQL batch and RPC responses.
    ///
    /// Like [`register`](Self::register), this replaces any previous
    /// registration for `query`.
    ///
    /// # Panics
    ///
    /// If `result_sets` is empty.
    pub fn register_result_sets(
        &mut self,
        query: impl Into<String>,
        result_sets: Vec<ResultSetResponse>,
    ) {
        let query = query.into().to_uppercase();
        let mut result_sets = result_sets.into_iter();
        let first = result_sets
            .next()
            .expect("register_result_sets needs at least one result set");
        self.register_with_data_classification(
            query.clone(),
            first.response,
            first.data_classification,
        );
        let following: Vec<_> = result_sets.collect();
        if !following.is_empty() {
            self.following_result_sets.insert(query, following);
        }
    }

    /// The result sets registered to follow this query's first one, if any.
    pub fn following_result_sets(&self, query: &str) -> &[ResultSetResponse] {
        self.following_result_sets
            .get(&query.to_uppercase())
            .map_or(&[], Vec::as_slice)
    }

    /// Register a query response that carries a DATACLASSIFICATION token,
    /// given as raw `0xA3` token bytes, between its ColMetadata and rows.
    /// Applies to both SQL batch and RPC responses.
    ///
    /// The bytes are sent whether or not the client negotiated the feature, so
    /// a test can also check how an unnegotiated client reacts.
    ///
    /// Like [`register`](Self::register), this replaces any previous
    /// registration for `query`.
    pub fn register_with_data_classification(
        &mut self,
        query: impl Into<String>,
        response: QueryResponse,
        data_classification: Vec<u8>,
    ) {
        let query = query.into().to_uppercase();
        self.register(query.clone(), response);
        self.data_classification.insert(query, data_classification);
    }

    /// The raw DATACLASSIFICATION token bytes registered for this query, if any.
    pub fn data_classification(&self, query: &str) -> &[u8] {
        self.data_classification
            .get(&query.to_uppercase())
            .map_or(&[], Vec::as_slice)
    }

    /// Register a query response whose info tokens are emitted *after* the
    /// last row, before the terminal DONE — where SQL Server puts an aggregate
    /// warning such as 8153. Unlike [`QueryResponse::with_info_tokens`], which
    /// sends them between ColMetadata and the rows, these are only reachable
    /// once a reader has consumed every row, so they exercise a driver's
    /// terminal read-ahead rather than its execute path.
    ///
    /// Held here rather than on [`QueryResponse`] so that adding it cannot
    /// invalidate an existing `QueryResponse` struct literal.
    ///
    /// Like [`register`](Self::register), this replaces any previous
    /// registration for `query`.
    pub fn register_with_trailing_info(
        &mut self,
        query: impl Into<String>,
        response: QueryResponse,
        trailing_info: Vec<InfoMessage>,
    ) {
        let query = query.into().to_uppercase();
        self.register(query.clone(), response);
        if !trailing_info.is_empty() {
            self.trailing_info.insert(query, trailing_info);
        }
    }

    /// Get a response for a query
    pub fn get(&self, query: &str) -> Option<&QueryResponse> {
        self.responses.get(&query.to_uppercase())
    }

    /// The info tokens registered to follow this query's last row, if any.
    pub fn trailing_info(&self, query: &str) -> &[InfoMessage] {
        self.trailing_info
            .get(&query.to_uppercase())
            .map_or(&[], Vec::as_slice)
    }

    /// Finds a registered response whose query text appears — encoded as
    /// UTF-16LE, matching the wire encoding of an RPC string parameter —
    /// anywhere inside `haystack`.
    ///
    /// Used to match `sp_prepexec` / `sp_execute` RPC requests (whose `@stmt`
    /// / declared SQL text carries the query verbatim) without needing a full
    /// RPC parameter parser: the mock server only needs to recognize a
    /// specific, test-registered statement, not decode arbitrary parameters.
    ///
    /// The comparison is byte-exact against the *uppercased* registered
    /// query (matching `register`'s case-insensitive key), so callers using
    /// this path must register and send the same-case (conventionally
    /// upper-case) SQL text — unlike [`get`](Self::get), which decodes and
    /// uppercases the incoming text before comparing. When several keys match,
    /// the longest one wins (tie-broken lexicographically), so results never
    /// depend on `HashMap` iteration order.
    pub fn get_by_contained_utf16_text(&self, haystack: &[u8]) -> Option<&QueryResponse> {
        self.get_by_contained_utf16_text_with_trailing_info(haystack)
            .map(|(response, _)| response)
    }

    /// [`get_by_contained_utf16_text`](Self::get_by_contained_utf16_text),
    /// also returning any info tokens registered to follow the last row.
    pub fn get_by_contained_utf16_text_with_trailing_info(
        &self,
        haystack: &[u8],
    ) -> Option<(&QueryResponse, &[InfoMessage])> {
        self.get_by_contained_utf16_text_with_extras(haystack)
            .map(|(response, _, trailing_info)| (response, trailing_info))
    }

    /// [`get_by_contained_utf16_text`](Self::get_by_contained_utf16_text),
    /// also returning any registered DATACLASSIFICATION token bytes and the
    /// info tokens registered to follow the last row.
    pub fn get_by_contained_utf16_text_with_extras(
        &self,
        haystack: &[u8],
    ) -> Option<(&QueryResponse, &[u8], &[InfoMessage])> {
        let query = self.find_by_contained_utf16_text(haystack)?;
        Some((
            &self.responses[query],
            self.data_classification(query),
            self.trailing_info(query),
        ))
    }

    /// The longest registered (upper-cased) query whose text appears in
    /// `haystack` as UTF-16LE, tie-broken lexicographically; see
    /// [`get_by_contained_utf16_text`](Self::get_by_contained_utf16_text).
    /// Use it as the key for [`data_classification`](Self::data_classification),
    /// [`following_result_sets`](Self::following_result_sets), and
    /// [`trailing_info`](Self::trailing_info).
    pub fn find_by_contained_utf16_text(&self, haystack: &[u8]) -> Option<&str> {
        self.responses
            .keys()
            .map(String::as_str)
            .filter(|query| {
                let needle: Vec<u8> = query
                    .encode_utf16()
                    .flat_map(|unit| unit.to_le_bytes())
                    .collect();
                !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
            })
            .max_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
    }
}

impl Default for QueryRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sql_data_types() {
        assert_eq!(SqlDataType::TinyInt.tds_type_code(), 0x26);
        assert_eq!(SqlDataType::SmallInt.tds_type_code(), 0x26);
        assert_eq!(SqlDataType::Int.tds_type_code(), 0x26);
        assert_eq!(SqlDataType::BigInt.tds_type_code(), 0x26);
        assert_eq!(SqlDataType::NVarChar.tds_type_code(), 0xE7);

        assert_eq!(SqlDataType::TinyInt.max_length(), 1);
        assert_eq!(SqlDataType::SmallInt.max_length(), 2);
        assert_eq!(SqlDataType::Int.max_length(), 4);
        assert_eq!(SqlDataType::BigInt.max_length(), 8);
        assert_eq!(SqlDataType::NVarChar.max_length(), 255);
    }

    #[test]
    fn test_column_value_write() {
        let mut buf = bytes::BytesMut::new();

        let null_val = ColumnValue::Null;
        assert_eq!(null_val.data_type(), SqlDataType::Int);
        null_val.write_to_buffer(&mut buf);
        assert_eq!(&buf[..], &[0]);
        buf.clear();

        let null_plp = ColumnValue::NVarCharMaxNull;
        assert_eq!(null_plp.data_type(), SqlDataType::NVarCharMax);
        null_plp.write_to_buffer(&mut buf);
        assert_eq!(&buf[..], &[0xFF; 8]);
        buf.clear();

        let nvarchar_val = ColumnValue::NVarChar("test".to_string());
        assert_eq!(nvarchar_val.data_type(), SqlDataType::NVarChar);
        nvarchar_val.write_to_buffer(&mut buf);
        // length is 4 u16 chars => 8 bytes, so 0x08 0x00 is the length followed by the utf16 LE bytes
        assert_eq!(&buf[0..2], &[8, 0]);
        buf.clear();

        let int_val = ColumnValue::Int(1);
        assert_eq!(int_val.data_type(), SqlDataType::Int);
        int_val.write_to_buffer(&mut buf);
        assert_eq!(&buf[..], &[4, 1, 0, 0, 0]);
    }

    #[test]
    fn scalar_and_plp_values_have_fixed_wire_bytes() {
        // MS-TDS 2.2.5.4.4, 2.2.5.5 and 2.2.7.20.
        let cases: Vec<(ColumnValue, &[u8])> = vec![
            (ColumnValue::TinyInt(255), &[1, 0xff]),
            (ColumnValue::SmallInt(-12345), &[2, 0xc7, 0xcf]),
            (ColumnValue::Int(0x1234_5678), &[4, 0x78, 0x56, 0x34, 0x12]),
            (
                ColumnValue::BigInt(0x0102_0304_0506_0708),
                &[8, 8, 7, 6, 5, 4, 3, 2, 1],
            ),
            (ColumnValue::Null, &[0]),
            (ColumnValue::NVarChar(String::new()), &[0, 0]),
            (
                ColumnValue::NVarChar("A\u{1f642}".to_string()),
                &[6, 0, 0x41, 0, 0x3d, 0xd8, 0x42, 0xde],
            ),
            (
                ColumnValue::NVarCharMax(Vec::new()),
                &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ),
            (ColumnValue::NVarCharMaxNull, &[0xff; 8]),
            (
                ColumnValue::NVarCharMax(vec![vec![0x41, 0xd83d], vec![0xde42]]),
                &[
                    6, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0x41, 0, 0x3d, 0xd8, 2, 0, 0, 0, 0x42,
                    0xde, 0, 0, 0, 0,
                ],
            ),
            (
                ColumnValue::VarBinaryMax(vec![vec![1, 2], vec![0xff]]),
                &[
                    3, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 1, 2, 1, 0, 0, 0, 0xff, 0, 0, 0, 0,
                ],
            ),
        ];
        for (value, expected) in cases {
            let mut actual = BytesMut::new();
            value.write_to_buffer(&mut actual);
            assert_eq!(actual.as_ref(), expected, "{value:?}");
        }
    }

    #[test]
    fn test_select_nvarchar_type() {
        let mut registry = QueryRegistry::new();
        registry.register(
            "SELECT 'test'",
            QueryResponse::new(
                vec![ColumnDefinition::new("", SqlDataType::NVarChar)],
                vec![Row::new(vec![ColumnValue::NVarChar("test".to_string())])],
            ),
        );
        let resp = registry
            .get("SELECT 'test'")
            .expect("registered query response should be available");
        assert_eq!(resp.columns.len(), 1);
        assert_eq!(resp.rows.len(), 1);
    }

    /// `register` replaces a previous registration, so it has to drop that
    /// key's trailing info too. Otherwise a plain re-registration silently
    /// inherits the earlier warnings and the mock emits them after a response
    /// that never asked for them.
    #[test]
    fn plain_register_clears_trailing_info_from_a_previous_registration() {
        let mut registry = QueryRegistry::new();
        registry.register_with_trailing_info(
            "SELECT trailing",
            QueryResponse::select_one(),
            vec![InfoMessage::new(8153, 10, "aggregate warning")],
        );
        assert_eq!(registry.trailing_info("SELECT trailing").len(), 1);

        registry.register("SELECT trailing", QueryResponse::select_one());

        assert!(
            registry.trailing_info("SELECT trailing").is_empty(),
            "the replacing response must not inherit the old warnings"
        );
    }

    /// `register` also clears every per-query setting made before it, as its
    /// documentation says, so a re-registered query starts plain. Each setting
    /// is checked as set first, so a cleared one proves the reset.
    #[test]
    fn register_clears_every_per_query_setting() {
        const QUERY: &str = "UPDATE T SET A = 1";
        let mut registry = QueryRegistry::new();
        registry.register(QUERY, QueryResponse::new(Vec::new(), Vec::new()));
        registry.close_connection_after(QUERY);
        registry.fin_session_after("update t set a = 1");
        registry.set_database_change(QUERY, "tempdb");
        registry.set_language_change(QUERY, "Deutsch");
        registry.set_update_count(QUERY, 3);
        let settings = |registry: &QueryRegistry| {
            (
                registry.closes_connection_after(QUERY),
                registry.fins_session_after(QUERY),
                registry.database_change(QUERY).map(str::to_owned),
                registry.language_change(QUERY).map(str::to_owned),
                registry.update_count(QUERY),
            )
        };
        assert_eq!(
            settings(&registry),
            (
                true,
                true,
                Some("tempdb".to_owned()),
                Some("Deutsch".to_owned()),
                Some(3)
            )
        );

        registry.register(QUERY, QueryResponse::select_one());

        assert_eq!(settings(&registry), (false, false, None, None, None));
    }

    /// The same key re-registered with new trailing info must carry only the
    /// new messages, not both sets.
    #[test]
    fn re_registering_trailing_info_replaces_rather_than_accumulates() {
        let mut registry = QueryRegistry::new();
        registry.register_with_trailing_info(
            "SELECT trailing",
            QueryResponse::select_one(),
            vec![InfoMessage::new(8153, 10, "first")],
        );
        registry.register_with_trailing_info(
            "SELECT trailing",
            QueryResponse::select_one(),
            vec![InfoMessage::new(8154, 10, "second")],
        );

        let trailing = registry.trailing_info("SELECT trailing");
        assert_eq!(trailing.len(), 1);
        assert_eq!(trailing[0].number, 8154);
    }

    /// Both lookups the server uses carry the registered classification bytes,
    /// and a plain re-registration drops them like it drops trailing info.
    #[test]
    fn data_classification_reaches_batch_and_rpc_lookups() {
        let mut registry = QueryRegistry::new();
        registry.register_with_data_classification(
            "SELECT classified",
            QueryResponse::select_one(),
            vec![0xA3, 0, 0],
        );
        let rpc_body: Vec<u8> = "SELECT CLASSIFIED"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();

        assert_eq!(
            registry.data_classification("select classified"),
            [0xA3, 0, 0]
        );
        let (_, data_classification, _) = registry
            .get_by_contained_utf16_text_with_extras(&rpc_body)
            .expect("RPC lookup should match the registered query");
        assert_eq!(data_classification, [0xA3, 0, 0]);

        registry.register("SELECT classified", QueryResponse::select_one());
        assert!(registry.data_classification("SELECT classified").is_empty());
    }

    /// Batch and RPC lookups both find the result sets after the first, and a
    /// plain re-registration drops them.
    #[test]
    fn following_result_sets_reach_batch_and_rpc_lookups() {
        let mut registry = QueryRegistry::new();
        registry.register_result_sets(
            "SELECT a; SELECT b",
            vec![
                ResultSetResponse::new(QueryResponse::select_one(), vec![0xA3, 1]),
                ResultSetResponse::new(QueryResponse::select_one(), vec![0xA3, 2]),
            ],
        );
        let rpc_body: Vec<u8> = "SELECT A; SELECT B"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();

        assert_eq!(
            registry.data_classification("select a; select b"),
            [0xA3, 1]
        );
        let query = registry
            .find_by_contained_utf16_text(&rpc_body)
            .expect("RPC lookup should match the registered query");
        let following = registry.following_result_sets(query);
        assert_eq!(following.len(), 1);
        assert_eq!(following[0].data_classification, [0xA3, 2]);

        registry.register("SELECT a; SELECT b", QueryResponse::select_one());
        assert!(
            registry
                .following_result_sets("SELECT a; SELECT b")
                .is_empty()
        );
    }

    /// When two overlapping keys match the same UTF-16LE buffer, the longest
    /// one wins deterministically rather than whichever `HashMap` visits first;
    /// equal-length matches break ties lexicographically.
    #[test]
    fn contained_utf16_lookup_prefers_the_longest_match_deterministically() {
        let rpc_body: Vec<u8> = "SELECT 10"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let tied_body: Vec<u8> = "SELECT A; SELECT B"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        for attempt in 0..20 {
            let mut registry = QueryRegistry::new();
            registry.register("SELECT 1", QueryResponse::select_one());
            registry.register("SELECT 10", QueryResponse::select_one());
            assert_eq!(
                registry.find_by_contained_utf16_text(&rpc_body),
                Some("SELECT 10"),
                "attempt {attempt}"
            );

            let mut tied = QueryRegistry::new();
            tied.register("SELECT A", QueryResponse::select_one());
            tied.register("SELECT B", QueryResponse::select_one());
            assert_eq!(
                tied.find_by_contained_utf16_text(&tied_body),
                Some("SELECT B"),
                "tie attempt {attempt}"
            );
        }
    }

    #[test]
    fn envchange_setters_reject_values_exceeding_b_varchar_limit_without_mutating() {
        let bmp_255 = "a".repeat(255);
        let bmp_256 = "a".repeat(256);
        let supp_255 = format!("{}a", "\u{1F4A1}".repeat(127));
        let supp_256 = "\u{1F4A1}".repeat(128);

        let mut registry = QueryRegistry::new();
        registry.set_database_change("USE X", bmp_255.clone());
        registry.set_language_change("USE X", supp_255.clone());
        assert_eq!(registry.database_change("USE X"), Some(bmp_255.as_str()));
        assert_eq!(registry.language_change("USE X"), Some(supp_255.as_str()));

        for (case, value) in [("256 BMP", &bmp_256), ("128 supplementary", &supp_256)] {
            let res_db = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                registry.set_database_change("USE X", value.clone());
            }));
            assert!(res_db.is_err(), "set_database_change accepted {case}");
            assert_eq!(
                registry.database_change("USE X"),
                Some(bmp_255.as_str()),
                "failed set_database_change mutated registry ({case})"
            );

            let res_lang = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                registry.set_language_change("USE X", value.clone());
            }));
            assert!(res_lang.is_err(), "set_language_change accepted {case}");
            assert_eq!(
                registry.language_change("USE X"),
                Some(supp_255.as_str()),
                "failed set_language_change mutated registry ({case})"
            );
        }
    }

    #[test]
    fn nvarchar_row_value_enforces_8000_byte_bounded_limit() {
        let bmp_4000 = "a".repeat(4_000);
        let bmp_4001 = "a".repeat(4_001);
        let supp_2000 = "\u{1F4A1}".repeat(2_000);
        let supp_2001 = "\u{1F4A1}".repeat(2_001);
        assert_eq!(supp_2000.encode_utf16().count(), 4_000);
        assert_eq!(supp_2001.chars().count(), 2_001);
        assert_eq!(supp_2001.encode_utf16().count(), 4_002);

        for (case, value) in [
            ("4,000 BMP units", &bmp_4000),
            ("2,000 supplementary chars (4,000 units)", &supp_2000),
        ] {
            let mut ok_buf = BytesMut::new();
            ColumnValue::NVarChar(value.clone()).write_to_buffer(&mut ok_buf);
            assert_eq!(&ok_buf[..2], &8_000u16.to_le_bytes(), "{case}");
            assert_eq!(ok_buf.len(), 2 + 8_000, "{case}");
        }

        for (case, value) in [
            ("4,001 BMP units (8,002 bytes)", bmp_4001),
            (
                "2,001 supplementary chars (4,002 units / 8,004 bytes)",
                supp_2001,
            ),
            ("32,768 BMP units (u16 wrap)", "a".repeat(32_768)),
        ] {
            assert!(
                std::panic::catch_unwind(|| {
                    let mut buf = BytesMut::new();
                    ColumnValue::NVarChar(value).write_to_buffer(&mut buf);
                })
                .is_err(),
                "{case} must be rejected"
            );
        }
    }

    #[test]
    fn set_update_count_rejects_incompatible_registered_response_without_mutating() {
        let mut ok_reg = QueryRegistry::new();
        ok_reg.set_update_count("UPDATE UNREG", 4);
        assert_eq!(ok_reg.update_count("UPDATE UNREG"), Some(4));
        ok_reg.register(
            "UPDATE DELAYED",
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_millis(5)),
        );
        ok_reg.set_update_count("UPDATE DELAYED", 9);
        assert_eq!(ok_reg.update_count("UPDATE DELAYED"), Some(9));

        type Setup = fn(&mut QueryRegistry, &str);
        let make_cases: [(&str, Setup); 8] = [
            ("columns", |r, q| {
                r.register(
                    q,
                    QueryResponse::new(
                        vec![ColumnDefinition::new("a", SqlDataType::Int)],
                        Vec::new(),
                    ),
                );
            }),
            ("rows", |r, q| {
                r.register(
                    q,
                    QueryResponse::new(Vec::new(), vec![Row::new(vec![ColumnValue::Int(1)])]),
                );
            }),
            ("info_tokens", |r, q| {
                r.register(
                    q,
                    QueryResponse::new(Vec::new(), Vec::new())
                        .with_info_tokens(vec![InfoMessage::new(50000, 10, "warn")]),
                );
            }),
            ("leading_error", |r, q| {
                r.register(
                    q,
                    QueryResponse::new(Vec::new(), Vec::new())
                        .with_leading_error(LeadingError::new(50001, 16, "lead")),
                );
            }),
            ("terminal_error", |r, q| {
                r.register(
                    q,
                    QueryResponse::error_only(TerminalError::new(50002, 16, "term")),
                );
            }),
            ("data_classification", |r, q| {
                r.register_with_data_classification(
                    q,
                    QueryResponse::new(Vec::new(), Vec::new()),
                    vec![0xA3, 0x00],
                );
            }),
            ("following_result_sets", |r, q| {
                r.register_result_sets(
                    q,
                    vec![
                        ResultSetResponse::new(
                            QueryResponse::new(Vec::new(), Vec::new()),
                            Vec::new(),
                        ),
                        ResultSetResponse::new(QueryResponse::select_one(), Vec::new()),
                    ],
                );
            }),
            ("trailing_info", |r, q| {
                r.register_with_trailing_info(
                    q,
                    QueryResponse::new(Vec::new(), Vec::new()),
                    vec![InfoMessage::new(8153, 10, "trailing")],
                );
            }),
        ];

        for (case, setup) in make_cases {
            let mut registry = QueryRegistry::new();
            let key = "UPDATE BAD";
            setup(&mut registry, key);
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                registry.set_update_count(key, 3);
            }));
            assert!(res.is_err(), "set_update_count accepted {case}");
            assert_eq!(
                registry.update_count(key),
                None,
                "failed set_update_count mutated update_counts ({case})"
            );
        }
    }
}
