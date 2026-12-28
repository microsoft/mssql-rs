// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! JSON output for `--format json`.
//!
//! Native sqlcmd runs the batches as usual and, instead of printing text, hands
//! each piece of output to a [`JsonDocument`]: the batches it sends, result
//! sets and their rows, row counts, and server messages. When sqlcmd exits it
//! calls [`JsonDocument::render`] with the connection details, the exit code
//! and whether the run was canceled or rejected, and prints the one JSON
//! document that returns, or has [`JsonDocument::write`] pass it on in pieces.
//! `serde_json` writes it, indented, with each row and column description on
//! one line:
//!
//! ```json
//! {
//!   "contractVersion": "1.0",
//!   "sqlcmd": {
//!     "version": "18.7.0001.1",
//!     "platform": "win-x64"
//!   },
//!   "connection": {
//!     "server": "tcp:localhost,1433",
//!     "database": "master",
//!     "authentication": "SqlPassword",
//!     "user": "app",
//!     "encrypt": true,
//!     "encryptMode": "mandatory",
//!     "trustServerCertificate": false,
//!     "serverVersion": "17.00.1000",
//!     "connectMs": 12
//!   },
//!   "startTime": "2026-10-03T02:40:11.483Z",
//!   "durationMs": 42,
//!   "executionStatus": "completed",
//!   "operationOutcome": "succeeded",
//!   "exitCode": 0,
//!   "output": [
//!     {
//!       "type": "batch",
//!       "index": 1,
//!       "durationMs": 4,
//!       "text": "SELECT id, name FROM t"
//!     },
//!     {
//!       "type": "resultSet",
//!       "columns": [
//!         { "ordinal": 0, "name": "id", "driverType": "int", "precision": 10, "scale": 0, "nullable": false },
//!         { "ordinal": 1, "name": "name", "driverType": "nvarchar", "size": 50, "nullable": true }
//!       ],
//!       "rows": [
//!         ["1", "a"],
//!         ["2", null]
//!       ],
//!       "rowsAffected": 2
//!     }
//!   ]
//! }
//! ```
//!
//! The document uses the versioned query-output contract
//! (`contractVersion` 1.0):
//!
//! - `executionStatus` says whether sqlcmd carried out the run (`completed`,
//!   `canceled`, `invalidInvocation`; `partial` and `failed` are defined by
//!   the contract but not produced by native sqlcmd), and `operationOutcome`
//!   what the run's operation came to (`succeeded`, `failed`, `canceled`,
//!   `notExecuted`). The operation `failed` when the run produced an error
//!   element (a SQL error, a timeout, a connection or login failure) or
//!   exited with a non-zero code, so a run whose error `-b` did not turn into
//!   an exit code is `failed` with `exitCode` 0. An informational message
//!   that arrives as an error element (see [`is_informational`]) never fails
//!   the operation. sqlcmd's exit code is unchanged by `--format json`.
//! - `connection` is described in [`super::contract`]: the server, database
//!   (left out when none is known), authentication and, for a SQL login, the
//!   `user`; whether the connection was `encrypt`ed (left out when no
//!   session was established, or the client cannot tell: with `optional`
//!   encryption the driver does not say whether the server asked for it), the
//!   `encryptMode` and `trustServerCertificate` that were asked for, and once
//!   connected the `serverVersion` and `connectMs`.
//! - Messages and errors carry what the console shows for them, and nothing
//!   else. An informational message (`PRINT`, severity 10 or less) is its
//!   `text`. An error SQL Server sent has the console's header, `number` (Msg),
//!   `severity` (Level), `state`, `server`, `procedure` and `line`, then its
//!   `text`; one the driver or sqlcmd raised has its `source` (the console's
//!   `Sqlcmd: Error: <source> :`) and its `text`. An error also has the ODBC
//!   `sqlState` when the driver gave one, and a stable `category`, derived
//!   from what is known about it, for a consumer that cannot read the text:
//!   - `authentication`: the server refused the login (error 18456 and its
//!     kin, SQLSTATE `28xxx`, a failed Microsoft Entra token);
//!   - `timeout`: a time limit ran out (SQLSTATE `HYT00`, `HYT01`: `Timeout
//!     expired`, `Login timeout expired`);
//!   - `cancellation`: the operation was canceled (SQLSTATE `HY008`);
//!   - `connection`: the server could not be reached or the link was lost
//!     (SQLSTATE `08xxx`, a driver that did not load), and any other error
//!     that arose while connecting;
//!   - `query`: SQL Server rejected a statement, or the driver failed while
//!     one ran;
//!   - `unsupportedOperation`: a command or option that `--format json` does
//!     not support.
//!
//!   An error of sqlcmd's own that fits none (an unreadable input file, say)
//!   has no `category`: it is left out rather than guessed.
//! - Columns are described as the driver describes them: `ordinal` and `name`
//!   always (`null` for an unnamed column), and `driverType`, `size`,
//!   `precision`, `scale` and `nullable` when the driver exposes them. Type
//!   names are not normalized.
//! - Values are strings, exactly as sqlcmd would print them (the same `-R`,
//!   `-k`, `-y` and `-Y` treatment), so no precision is
//!   lost and every SQL type has a representation. SQL `NULL` is JSON `null`,
//!   which keeps it distinct from the string `"NULL"`. The output of `FOR
//!   JSON` and `FOR XML` is ordinary string values, row by row, as the server
//!   returned them.
//!
//! - Server discovery (`sqlcmd -L` and `-Lc`, which differ only in the text
//!   heading) is one `serverList` entry whose `servers` are the names found,
//!   in order, as strings. An empty list is a discovery that found nothing; a
//!   failed one has no `serverList`, only its `error` entries. The entry is
//!   neither a result set nor a batch and implies no connection. It is written
//!   with one server per line, as a row is.
//!
//! `output` lists entries in the order they began: a result set takes its place
//! when its columns arrive, and all its rows stay inside it. A message the
//! server sends while a result set's rows are still arriving therefore follows
//! that whole result set, not the row it arrived after.
//!
//! The document is written at exit, because it starts with details only known
//! then (the exit code, the duration) and must stay one valid JSON value even
//! when sqlcmd stops part-way. Until then each row is kept as the line of JSON
//! it is written as, so memory grows with the output. `write` never builds the
//! whole text; `render` returns it as one string. Text output remains the way
//! to stream very large results.

use std::io;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Serialize, Serializer};
use serde_json::ser::{Formatter, PrettyFormatter};

pub use super::contract::{CONTRACT_VERSION, PLATFORM};
use super::contract::{
    ConnectionView, DATABASE_ERRORS, ErrorCategory, LOGIN_ERRORS, NoExtras, SqlcmdView,
    is_informational, trust_server_certificate,
};

/// Connection details for the document's `connection` object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Connection {
    /// The server named on the command line; `null` when unknown.
    pub server: Option<String>,
    /// The database in use once connected, or the one named on the command
    /// line; left out when unknown.
    pub database: Option<String>,
    /// How sqlcmd authenticated, e.g. `Integrated` or `SqlPassword`.
    pub authentication: Option<String>,
    /// The login name of a SQL login (`-U`); left out for any other.
    pub user: Option<String>,
    /// Whether the connection was encrypted; `None` when no session was
    /// established, or when it cannot be told, and then left out.
    pub encrypt: Option<bool>,
    /// The encryption mode asked for: `mandatory`, `optional` or `strict`.
    pub encrypt_mode: Option<String>,
    /// Whether the server's certificate was to be trusted without validation.
    pub trust_server_certificate: Option<bool>,
}

/// How the run ended, besides its exit code. With the exit code and the errors
/// it produced it decides `executionStatus` and `operationOutcome`. Each error
/// carries what the console shows for it (a server error's number and state)
/// and a `category`, derived from what is known about it, so new error numbers
/// need no update here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunEnd {
    /// sqlcmd ran to its end; the exit code and the errors say whether the
    /// work succeeded.
    #[default]
    Finished,
    /// The run was canceled, e.g. with Ctrl+C.
    Canceled,
    /// The command line was rejected, so nothing ran.
    InvalidInvocation,
}

/// `executionStatus` and `operationOutcome` for a run that ended as `end` with
/// `exit_code`, having produced an error or not (an informational message is
/// not one). An error fails the operation
/// whatever the exit code: `--format json` changes only how the run is
/// represented, so `-b` and `-V` still decide the exit code, which an error
/// can leave at 0.
fn status_and_outcome(
    end: RunEnd,
    exit_code: i32,
    produced_error: bool,
) -> (&'static str, &'static str) {
    match end {
        RunEnd::Finished if exit_code == 0 && !produced_error => ("completed", "succeeded"),
        RunEnd::Finished => ("completed", "failed"),
        RunEnd::Canceled => ("canceled", "canceled"),
        RunEnd::InvalidInvocation => ("invalidInvocation", "notExecuted"),
    }
}

/// The `source` of an error sqlcmd raised itself, as the console prints it.
const SQLCMD_SOURCE: &str = "Sqlcmd";

/// A result-set column, as the driver describes it. Only `name` is always
/// known; everything else is rendered only when the driver exposed it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Column {
    /// `None` for an unnamed column, rendered as JSON `null`.
    pub name: Option<String>,
    /// The type name exactly as the driver reports it, e.g. `nvarchar` or
    /// `int identity`.
    pub driver_type: Option<String>,
    /// Size in characters (character types) or bytes (binary types).
    pub size: Option<i64>,
    pub precision: Option<i32>,
    pub scale: Option<i32>,
    pub nullable: Option<bool>,
}

/// A message or error, with what the console shows for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    /// `true` for an error, `false` for an informational message such as
    /// `PRINT`.
    pub is_error: bool,
    /// The error number (`Msg`), 0 when there is none.
    pub number: i32,
    /// The severity (`Level`).
    pub severity: i32,
    pub state: i32,
    /// The server that sent it, as the console's `Server` shows it.
    pub server: Option<String>,
    /// The stored procedure the message came from, when there was one.
    pub procedure: Option<String>,
    /// The line the server reported, when it reported one.
    pub line: Option<i32>,
    /// Who reported it, when it did not come from the server: the driver (e.g.
    /// `Microsoft ODBC Driver 18 for SQL Server`) or `Sqlcmd` itself.
    pub source: Option<String>,
    /// The ODBC SQLSTATE, when the driver gave one.
    pub sql_state: Option<String>,
    /// What the caller knows of the error's class, when it knows better than
    /// the library can derive it (see [`ErrorCategory`]); `None` leaves it to
    /// the library.
    pub category: Option<ErrorCategory>,
    pub text: String,
}

impl Message {
    /// Whether a message only informs (see [`is_informational`]): a message
    /// that is not an error, or an error-path one that has no category and is
    /// informational. Such a message never fails the operation and is written
    /// as a `message` entry. It is the one definition the classification, the
    /// entry type and the outcome all use; a category the host supplied makes
    /// an error-path message an error whatever it says.
    fn informs_only(&self) -> bool {
        !self.is_error
            || (self.category.is_none()
                && is_informational(
                    self.sql_state.as_deref(),
                    Some(i64::from(self.number)),
                    Some(i64::from(self.severity)),
                ))
    }
}

/// Why a call could not be applied to the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatError {
    /// Statistics arrived before a batch was started.
    NoBatch,
    /// Statistics must describe at least one transaction and finite rates.
    InvalidStatistics,
    /// A row or count arrived when no result set was open.
    NoResultSet,
    /// A result set was started while another was still open.
    ResultSetOpen,
    /// A row's value count differs from the result set's column count.
    ColumnCountMismatch { expected: usize, actual: usize },
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormatError::NoBatch => write!(f, "no batch has been started"),
            FormatError::InvalidStatistics => write!(f, "invalid batch statistics"),
            FormatError::NoResultSet => write!(f, "no result set is open"),
            FormatError::ResultSetOpen => write!(f, "a result set is already open"),
            FormatError::ColumnCountMismatch { expected, actual } => {
                write!(
                    f,
                    "a row has {actual} values but the result set has {expected} columns"
                )
            }
        }
    }
}

impl std::error::Error for FormatError {}

#[derive(Debug, Clone, PartialEq)]
enum Output {
    Batch {
        index: u32,
        text: Option<String>,
        started: Instant,
        duration_ms: Option<u64>,
        statistics: Option<BatchStatistics>,
    },
    ResultSet {
        columns: Vec<Column>,
        rows: Rows,
        rows_affected: Option<i64>,
    },
    RowsAffected(i64),
    Message(Message),
    ServerList(Vec<String>),
}

/// A result set's rows, kept only as the JSON text they are written as, one row
/// per line: a line break inside a value is escaped, so none can be mistaken
/// for the end of a row. The text is held in segments that never grow, so
/// adding a row doesn't copy the ones before it.
#[derive(Debug, Clone, Default, PartialEq)]
struct Rows {
    segments: Vec<String>,
}

/// The most text a segment of [`Rows`] holds, unless a single row is longer.
const SEGMENT_BYTES: usize = 1 << 20;

impl Rows {
    /// Adds a row's line, `\n` included, to the last segment or, when it
    /// doesn't fit there, to a new one. The first segment is as long as the
    /// first row and each one after it twice the last, up to the limit, so
    /// that thousands of small result sets stay small.
    fn push(&mut self, line: &str) {
        let doubled = match self.segments.last_mut() {
            Some(last) if line.len() <= last.capacity() - last.len() => {
                last.push_str(line);
                return;
            }
            Some(last) => last.capacity() * 2,
            None => 0,
        };
        let mut segment = String::with_capacity(doubled.min(SEGMENT_BYTES).max(line.len()));
        segment.push_str(line);
        self.segments.push(segment);
    }

    /// Gives back what the last segment reserved for rows that didn't come.
    fn shrink_to_fit(&mut self) {
        if let Some(last) = self.segments.last_mut() {
            last.shrink_to_fit();
        }
    }
}

impl Serialize for Rows {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let lines = self
            .segments
            .iter()
            .flat_map(|segment| segment.split_terminator('\n'));
        serializer.collect_seq(lines.map(JsonText))
    }
}

/// Text that is JSON already. It is serialized as bytes, which [`Layout`]
/// writes as they are.
struct JsonText<'a>(&'a str);

impl Serialize for JsonText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0.as_bytes())
    }
}

/// The values native sqlcmd prints for `-p`, using its existing timing rules.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchStatistics {
    /// The negotiated packet size, or unknown when the driver did not expose it.
    pub packet_size: Option<u32>,
    pub transactions: u32,
    pub total_ms: u64,
    pub average_ms: f64,
    pub per_second: f64,
}

/// Collects one invocation's output, in order, and renders it as JSON.
#[derive(Debug)]
pub struct JsonDocument {
    /// When the document was created, which native sqlcmd does at startup,
    /// before it connects: wall-clock time for `startTime`, and a monotonic
    /// one for the durations.
    start_unix_ms: u64,
    start: Instant,
    connecting: Option<Instant>,
    /// A connection attempt is under way: its errors are the connection's.
    connecting_now: bool,
    /// Where in `output` the errors of the current connection attempt are whose
    /// category was derived here, not supplied by the host.
    derived_in_attempt: Vec<usize>,
    /// SQL Server accepted the login in the current attempt and could not open
    /// the database: its refusal, wherever it comes, is not about the
    /// credentials.
    login_accepted: bool,
    server_version: Option<String>,
    connect_ms: Option<u64>,
    output: Vec<Output>,
    /// Index in `output` of the result set rows are added to. A message can
    /// arrive between two rows of the same result set, so this is not always
    /// the last entry.
    current_result_set: Option<usize>,
    /// Index in `output` of the batch that is running.
    current_batch: Option<usize>,
    /// Most recently started batch, retained after it ends for `-p`.
    last_batch: Option<usize>,
    batches: u32,
    /// The line of the row being added, kept to reuse its allocation.
    line: Vec<u8>,
}

impl Default for JsonDocument {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonDocument {
    /// Creates an empty document, starting the clock for `startTime` and
    /// `durationMs`.
    pub fn new() -> Self {
        let start_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        Self::starting_at(start_unix_ms, Instant::now())
    }

    /// Creates an empty document whose clock started at the given times.
    fn starting_at(start_unix_ms: u64, start: Instant) -> Self {
        Self {
            start_unix_ms,
            start,
            connecting: None,
            connecting_now: false,
            derived_in_attempt: Vec::new(),
            login_accepted: false,
            server_version: None,
            connect_ms: None,
            output: Vec::new(),
            current_result_set: None,
            current_batch: None,
            last_batch: None,
            batches: 0,
            line: Vec::new(),
        }
    }

    /// Notes that sqlcmd started connecting. A reconnect (`:CONNECT`) that
    /// fails keeps the live connection, so what that connection reported stays
    /// until [`connected`](Self::connected) replaces it.
    pub fn connecting(&mut self) {
        self.connecting_at(Instant::now());
    }

    fn connecting_at(&mut self, now: Instant) {
        self.connecting = Some(now);
        self.connecting_now = true;
        self.derived_in_attempt.clear();
        self.login_accepted = false;
    }

    /// Notes that sqlcmd connected, and the version the server reported.
    /// `connectMs` runs from the matching [`connecting`](Self::connecting),
    /// or from the start if there was none. A later connection (`:CONNECT`)
    /// replaces both.
    pub fn connected(&mut self, server_version: Option<String>) {
        self.connected_at(server_version, Instant::now());
    }

    fn connected_at(&mut self, server_version: Option<String>, now: Instant) {
        let from = self.connecting.take().unwrap_or(self.start);
        self.connecting_now = false;
        self.connect_ms = Some(millis_between(from, now));
        self.server_version = server_version;
    }

    /// Starts a batch sent to the server. `text` is the batch as sent, or
    /// `None` to leave it out (sqlcmd includes it only with `-e`). A batch
    /// still running is ended first, and a result set still open is closed
    /// without a count, so the new batch's rows cannot land in it.
    pub fn begin_batch(&mut self, text: Option<String>) {
        self.begin_batch_at(text, Instant::now());
    }

    fn begin_batch_at(&mut self, text: Option<String>, now: Instant) {
        self.end_batch_at(now);
        // A batch runs on the connection that is live, whatever became of a
        // reconnect that failed before it.
        self.connecting_now = false;
        self.current_result_set = None;
        self.batches += 1;
        self.current_batch = Some(self.output.len());
        self.last_batch = self.current_batch;
        self.output.push(Output::Batch {
            index: self.batches,
            text,
            started: now,
            duration_ms: None,
            statistics: None,
        });
    }

    /// Attaches `-p` values to the latest batch, including one already ended.
    pub fn set_batch_statistics(&mut self, statistics: BatchStatistics) -> Result<(), FormatError> {
        if statistics.transactions == 0
            || !statistics.average_ms.is_finite()
            || statistics.average_ms < 0.0
            || !statistics.per_second.is_finite()
            || statistics.per_second < 0.0
        {
            return Err(FormatError::InvalidStatistics);
        }
        let Some(Output::Batch {
            statistics: slot, ..
        }) = self.last_batch.and_then(|index| self.output.get_mut(index))
        else {
            return Err(FormatError::NoBatch);
        };
        *slot = Some(statistics);
        Ok(())
    }

    /// Ends the running batch, recording how long it took. Does nothing when
    /// no batch is running.
    pub fn end_batch(&mut self) {
        self.end_batch_at(Instant::now());
    }

    fn end_batch_at(&mut self, now: Instant) {
        if let Some(Output::Batch {
            started,
            duration_ms,
            ..
        }) = self
            .current_batch
            .take()
            .and_then(|index| self.output.get_mut(index))
        {
            *duration_ms = Some(millis_between(*started, now));
        }
    }

    /// Starts a result set; the rows that follow belong to it. The one before
    /// must have been ended, or it could never get its count: starting one
    /// while another is open is rejected, and the open one is closed without
    /// a count, so no later row can land in it.
    pub fn begin_result_set(&mut self, columns: Vec<Column>) -> Result<(), FormatError> {
        if self.current_result_set.take().is_some() {
            return Err(FormatError::ResultSetOpen);
        }
        self.current_result_set = Some(self.output.len());
        self.output.push(Output::ResultSet {
            columns,
            rows: Rows::default(),
            rows_affected: None,
        });
        Ok(())
    }

    /// Adds a row to the current result set. `None` is SQL `NULL`.
    pub fn add_row(&mut self, values: Vec<Option<String>>) -> Result<(), FormatError> {
        let Some(Output::ResultSet { columns, rows, .. }) = self
            .current_result_set
            .and_then(|index| self.output.get_mut(index))
        else {
            return Err(FormatError::NoResultSet);
        };
        if values.len() != columns.len() {
            return Err(FormatError::ColumnCountMismatch {
                expected: columns.len(),
                actual: values.len(),
            });
        }
        // A panic in the middle of a row, which the C boundary turns into a
        // status, leaves the start of that row here.
        self.line.clear();
        // A row on its own is the outermost value, so its line starts at depth 1.
        write_json(&values, 1, &mut self.line).expect("a row always serializes");
        rows.push(str::from_utf8(&self.line).expect("serde_json writes only UTF-8"));
        self.line.clear();
        self.line.shrink_to(SEGMENT_BYTES);
        Ok(())
    }

    /// Ends the current result set with the count sqlcmd reports for it, or
    /// none (`SET NOCOUNT ON`). Rows can no longer be added to it.
    pub fn end_result_set(&mut self, rows_affected: Option<i64>) -> Result<(), FormatError> {
        let Some(Output::ResultSet {
            rows,
            rows_affected: count,
            ..
        }) = self
            .current_result_set
            .take()
            .and_then(|index| self.output.get_mut(index))
        else {
            return Err(FormatError::NoResultSet);
        };
        rows.shrink_to_fit();
        *count = rows_affected;
        Ok(())
    }

    /// Records the "(n rows affected)" of a statement that returned no result
    /// set.
    pub fn add_rows_affected(&mut self, count: i64) {
        self.output.push(Output::RowsAffected(count));
    }

    /// Records a server message or error. An error that has no category yet
    /// gets the one that can be derived from it and from where the run is.
    pub fn add_message(&mut self, mut message: Message) {
        let derived = message.is_error && message.category.is_none();
        if derived {
            message.category = self.classify(&message);
        }
        if message.is_error && self.connecting_now {
            self.settle_accepted_login(&mut message, derived);
            if derived {
                self.derived_in_attempt.push(self.output.len());
            }
        }
        self.output.push(Output::Message(message));
    }

    /// SQL Server accepts the login but cannot open the database: the driver
    /// returns the login's 18456 with the database's 4060 or 4064, in either
    /// order. The refusal is then not about the credentials, so, as in the
    /// diagnose report ([`ErrorCategory::when_login_accepted`]), it is a
    /// connection error, whichever of the two came first in the attempt. Only a
    /// category derived here is settled: one the host supplied stands.
    fn settle_accepted_login(&mut self, message: &mut Message, derived: bool) {
        let is_refusal = |m: &Message| {
            u32::try_from(m.number).is_ok_and(|n| LOGIN_ERRORS.contains(&n))
                && m.category == Some(ErrorCategory::Authentication)
        };
        if u32::try_from(message.number).is_ok_and(|n| DATABASE_ERRORS.contains(&n)) {
            self.login_accepted = true;
            for &index in &self.derived_in_attempt {
                if let Some(Output::Message(earlier)) = self.output.get_mut(index)
                    && is_refusal(earlier)
                {
                    earlier.category = earlier.category.map(ErrorCategory::when_login_accepted);
                }
            }
        } else if self.login_accepted && derived && is_refusal(message) {
            message.category = message.category.map(ErrorCategory::when_login_accepted);
        }
    }

    /// The class of an error, in the stages [`ErrorCategory`] describes: what
    /// its number and SQLSTATE say of it ([`ErrorCategory::from_identifiers`]);
    /// otherwise, for an error of the driver or the server, where it arose: the
    /// connection's while connecting, a statement's when SQL Server sent it or
    /// a batch has run; and none for sqlcmd's own errors, which are about the
    /// command line or a file, whatever the phase the run is in (a failed
    /// `:CONNECT` does not make a later unreadable `:r` file a connection
    /// error).
    fn classify(&self, message: &Message) -> Option<ErrorCategory> {
        if message.informs_only() {
            return None;
        }
        if let Some(category) = ErrorCategory::from_identifiers(
            Some(i64::from(message.number)),
            message.sql_state.as_deref(),
        ) {
            return Some(category);
        }
        let own = message.source.as_deref() == Some(SQLCMD_SOURCE);
        if own {
            None
        } else if self.connecting_now {
            Some(ErrorCategory::Connection)
        } else if message.source.is_none() || self.batches > 0 {
            // SQL Server's error, or the driver's while a statement ran.
            Some(ErrorCategory::Query)
        } else {
            None
        }
    }

    /// Records the server names `sqlcmd -L` (or `-Lc`) discovered, in the order
    /// found, duplicates and empty names included. An empty list is a
    /// discovery that found nothing; a discovery that failed records no list,
    /// only its errors (see [`add_message`](Self::add_message)). It implies no
    /// connection and leaves `connection` alone.
    pub fn add_server_list(&mut self, servers: Vec<String>) {
        self.output.push(Output::ServerList(servers));
    }

    /// Renders the whole document, ending with a newline.
    ///
    /// `end` says whether the run was canceled or rejected; otherwise the exit
    /// code and the errors recorded decide whether the operation succeeded.
    pub fn render(
        &self,
        version: &str,
        connection: &Connection,
        exit_code: i32,
        end: RunEnd,
    ) -> Result<String, serde_json::Error> {
        self.render_at(version, connection, exit_code, end, Instant::now())
    }

    /// Writes to `out` what [`render`](Self::render) returns, without building
    /// it in memory first, and flushes `out`.
    pub fn write(
        &self,
        version: &str,
        connection: &Connection,
        exit_code: i32,
        end: RunEnd,
        out: impl io::Write,
    ) -> io::Result<()> {
        let document = self.view(version, connection, exit_code, end, Instant::now());
        write_json(&document, ONE_LINE_DEPTH, out)
    }

    fn render_at(
        &self,
        version: &str,
        connection: &Connection,
        exit_code: i32,
        end: RunEnd,
        now: Instant,
    ) -> Result<String, serde_json::Error> {
        let document = self.view(version, connection, exit_code, end, now);
        to_json_string(&document, ONE_LINE_DEPTH)
    }

    /// The document as it is written at `now`.
    fn view<'a>(
        &'a self,
        version: &'a str,
        connection: &'a Connection,
        exit_code: i32,
        end: RunEnd,
        now: Instant,
    ) -> DocumentView<'a> {
        let produced_error = self
            .output
            .iter()
            .any(|item| matches!(item, Output::Message(m) if !m.informs_only()));
        let (execution_status, operation_outcome) =
            status_and_outcome(end, exit_code, produced_error);
        let session = self.connect_ms.is_some();
        DocumentView {
            contract_version: CONTRACT_VERSION,
            sqlcmd: SqlcmdView::new(version),
            connection: ConnectionView {
                server: connection.server.as_deref(),
                database: connection.database.as_deref(),
                authentication: connection.authentication.as_deref(),
                user: connection.user.as_deref(),
                encrypt: connection.encrypt.filter(|_| session),
                encrypt_mode: connection.encrypt_mode.as_deref(),
                trust_server_certificate: trust_server_certificate(
                    connection.encrypt_mode.as_deref(),
                    connection.trust_server_certificate,
                ),
                server_version: self.server_version.as_deref(),
                connect_ms: self.connect_ms,
                target_type: None,
                extras: NoExtras {},
            },
            start_time: utc_timestamp(self.start_unix_ms),
            duration_ms: millis_between(self.start, now),
            execution_status,
            operation_outcome,
            exit_code,
            output: self
                .output
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    // The batch still running is timed up to the render.
                    let running = (self.current_batch == Some(index)).then_some(now);
                    OutputView::new(item, running)
                })
                .collect(),
        }
    }
}

/// How deep a row or a column description sits: document, `output`, an
/// entry, its `rows` or `columns`, then the row or column itself.
const ONE_LINE_DEPTH: usize = 5;

/// Writes `value` with [`Layout`] and ends it with a newline.
pub(crate) fn to_json_string<T: Serialize + ?Sized>(
    value: &T,
    one_line_depth: usize,
) -> Result<String, serde_json::Error> {
    let mut out = Vec::new();
    write_json(value, one_line_depth, &mut out).map_err(serde::ser::Error::custom)?;
    // serde_json writes only UTF-8.
    String::from_utf8(out).map_err(serde::ser::Error::custom)
}

/// [`to_json_string`] into `out`, which is flushed.
fn write_json<T: Serialize + ?Sized>(
    value: &T,
    one_line_depth: usize,
    mut out: impl io::Write,
) -> io::Result<()> {
    let mut serializer =
        serde_json::Serializer::with_formatter(&mut out, Layout::new(one_line_depth));
    value.serialize(&mut serializer)?;
    out.write_all(b"\n")?;
    out.flush()
}

/// serde_json's indented layout, except that anything nested `one_line_depth`
/// deep or deeper (a row or a column description in the JSON document) is
/// written on one line:
/// `["master", "1", null]`, `{ "ordinal": 0, "name": "id" }`.
struct Layout {
    pretty: PrettyFormatter<'static>,
    depth: usize,
    one_line_depth: usize,
}

impl Layout {
    fn new(one_line_depth: usize) -> Self {
        Self {
            pretty: PrettyFormatter::new(),
            depth: 0,
            one_line_depth,
        }
    }

    fn one_line(&self) -> bool {
        self.depth >= self.one_line_depth
    }
}

impl Formatter for Layout {
    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth += 1;
        if self.one_line() {
            writer.write_all(b"[")
        } else {
            self.pretty.begin_array(writer)
        }
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        let result = if self.one_line() {
            writer.write_all(b"]")
        } else {
            self.pretty.end_array(writer)
        };
        self.depth -= 1;
        result
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if !self.one_line() {
            self.pretty.begin_array_value(writer, first)
        } else if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn end_array_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        if self.one_line() {
            Ok(())
        } else {
            self.pretty.end_array_value(writer)
        }
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth += 1;
        if self.one_line() {
            writer.write_all(b"{")
        } else {
            self.pretty.begin_object(writer)
        }
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        let result = if self.one_line() {
            writer.write_all(b" }")
        } else {
            self.pretty.end_object(writer)
        };
        self.depth -= 1;
        result
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if !self.one_line() {
            self.pretty.begin_object_key(writer, first)
        } else if first {
            writer.write_all(b" ")
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        if self.one_line() {
            writer.write_all(b": ")
        } else {
            self.pretty.begin_object_value(writer)
        }
    }

    fn end_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        if self.one_line() {
            Ok(())
        } else {
            self.pretty.end_object_value(writer)
        }
    }

    /// The only bytes serialized with this layout are [`JsonText`].
    fn write_byte_array<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        value: &[u8],
    ) -> io::Result<()> {
        writer.write_all(value)
    }
}

// The document as serde writes it. The views borrow from `JsonDocument`, so
// rendering copies no values; field order is the contract's order, and
// optional fields are left out when absent.

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DocumentView<'a> {
    contract_version: &'static str,
    sqlcmd: SqlcmdView<'a>,
    connection: ConnectionView<'a, NoExtras>,
    start_time: String,
    duration_ms: u64,
    execution_status: &'static str,
    operation_outcome: &'static str,
    exit_code: i32,
    output: Vec<OutputView<'a>>,
}

/// One `output` entry, tagged with its `type`.
#[derive(Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum OutputView<'a> {
    Batch {
        index: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        statistics: Option<BatchStatistics>,
    },
    ResultSet {
        columns: Vec<ColumnView<'a>>,
        rows: &'a Rows,
        #[serde(skip_serializing_if = "Option::is_none")]
        rows_affected: Option<i64>,
    },
    RowsAffected {
        count: i64,
    },
    Message(MessageView<'a>),
    Error(MessageView<'a>),
    ServerList {
        servers: &'a [String],
    },
}

impl<'a> OutputView<'a> {
    /// The entry for `item`; `now` is given for the batch still running.
    fn new(item: &'a Output, now: Option<Instant>) -> Self {
        match item {
            Output::Batch {
                index,
                text,
                started,
                duration_ms,
                statistics,
            } => OutputView::Batch {
                index: *index,
                duration_ms: duration_ms.or_else(|| now.map(|now| millis_between(*started, now))),
                text: text.as_deref(),
                statistics: *statistics,
            },
            Output::ResultSet {
                columns,
                rows,
                rows_affected,
            } => OutputView::ResultSet {
                columns: columns
                    .iter()
                    .enumerate()
                    .map(|(ordinal, column)| ColumnView::new(ordinal, column))
                    .collect(),
                rows,
                rows_affected: *rows_affected,
            },
            Output::RowsAffected(count) => OutputView::RowsAffected { count: *count },
            Output::Message(message) if !message.informs_only() => {
                OutputView::Error(MessageView::new(message))
            }
            Output::Message(message) => OutputView::Message(MessageView::new(message)),
            Output::ServerList(servers) => OutputView::ServerList { servers },
        }
    }
}

/// A `columns` entry: `ordinal` and `name` always, the rest only when the
/// driver exposed it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ColumnView<'a> {
    ordinal: usize,
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    driver_type: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    precision: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scale: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nullable: Option<bool>,
}

impl<'a> ColumnView<'a> {
    fn new(ordinal: usize, column: &'a Column) -> Self {
        Self {
            ordinal,
            name: column.name.as_deref(),
            driver_type: column.driver_type.as_deref(),
            size: column.size,
            precision: column.precision,
            scale: column.scale,
            nullable: column.nullable,
        }
    }
}

/// A message or error, as the console shows it: a message is its text; an
/// error SQL Server sent has the console's header (Msg, Level, State, Server,
/// Procedure, Line) and its text; one the driver or sqlcmd raised has its
/// source (`Sqlcmd: Error: <source> :`) and its text. An error also has the
/// ODBC `sqlState` when the driver gave one, and its `category`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MessageView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    procedure: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_state: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<&'static str>,
    text: &'a str,
}

impl<'a> MessageView<'a> {
    fn new(message: &'a Message) -> Self {
        // The header the console prints for an error SQL Server sent; an error
        // the driver or sqlcmd raised is printed with its source instead.
        let server_error = message.is_error && message.source.is_none();
        // The driver's own error number, when it gave one (0 is none).
        let driver_number = message.is_error && message.number != 0;
        Self {
            number: (server_error || driver_number).then_some(message.number),
            severity: server_error.then_some(message.severity),
            state: server_error.then_some(message.state),
            server: message.server.as_deref().filter(|_| server_error),
            procedure: message.procedure.as_deref().filter(|_| server_error),
            line: message.line.filter(|_| server_error),
            source: message.source.as_deref().filter(|_| message.is_error),
            sql_state: message.sql_state.as_deref().filter(|_| message.is_error),
            category: message
                .category
                .filter(|_| message.is_error)
                .map(ErrorCategory::name),
            text: if message.is_error {
                message.text.trim()
            } else {
                &message.text
            },
        }
    }
}

fn millis_between(from: Instant, to: Instant) -> u64 {
    u64::try_from(to.saturating_duration_since(from).as_millis()).unwrap_or(u64::MAX)
}

/// Formats milliseconds since the Unix epoch as an RFC 3339 UTC timestamp with
/// milliseconds, e.g. `2026-10-03T02:40:11.483Z`.
pub(crate) fn utc_timestamp(unix_ms: u64) -> String {
    utc_timestamp_signed(i64::try_from(unix_ms).unwrap_or(i64::MAX))
}

/// [`utc_timestamp`] for a time that may precede the epoch, as a certificate's
/// validity may.
pub(crate) fn utc_timestamp_signed(unix_ms: i64) -> String {
    let millis = unix_ms.rem_euclid(1000);
    let seconds = unix_ms.div_euclid(1000);
    let (hour, minute, second) = (
        seconds.rem_euclid(86_400) / 3600,
        seconds.rem_euclid(3600) / 60,
        seconds.rem_euclid(60),
    );
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let days = seconds.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 2026-10-03T02:40:11.483Z
    const START_UNIX_MS: u64 = 1_790_995_211_483;

    fn connection() -> Connection {
        Connection {
            server: Some("localhost".to_string()),
            database: Some("master".to_string()),
            authentication: Some("SqlPassword".to_string()),
            encrypt: Some(true),
            encrypt_mode: Some("mandatory".to_string()),
            trust_server_certificate: Some(false),
            user: None,
        }
    }

    fn column(name: &str) -> Column {
        Column {
            name: Some(name.to_string()),
            driver_type: Some("int".to_string()),
            ..Column::default()
        }
    }

    fn message(is_error: bool, text: &str) -> Message {
        Message {
            is_error,
            number: if is_error { 50000 } else { 0 },
            state: 1,
            severity: if is_error { 16 } else { 0 },
            text: text.to_string(),
            ..Message::default()
        }
    }

    /// A document whose clock started at a known time, and that instant.
    fn document() -> (JsonDocument, Instant) {
        let start = Instant::now();
        (JsonDocument::starting_at(START_UNIX_MS, start), start)
    }

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    /// The segments holding a result set's rows.
    fn segments(output: &Output) -> &[String] {
        let Output::ResultSet { rows, .. } = output else {
            panic!("not a result set: {output:?}");
        };
        &rows.segments
    }

    /// The `output` array of a rendered document, from its opening bracket.
    fn output(rendered: &str) -> &str {
        rendered.split("\"output\": ").nth(1).unwrap()
    }

    /// The `output` array of a rendered document, parsed.
    fn output_value(rendered: &str) -> serde_json::Value {
        let document: serde_json::Value = serde_json::from_str(rendered).unwrap();
        document["output"].clone()
    }

    #[test]
    fn renders_the_header_and_an_empty_output() {
        let (document, start) = document();
        let rendered = document
            .render_at(
                "18.5.1.1",
                &connection(),
                0,
                RunEnd::Finished,
                after(start, 42),
            )
            .unwrap();
        assert_eq!(
            rendered,
            format!(
                "{{\n  \"contractVersion\": \"1.0\",\n  \"sqlcmd\": {{\n    \"version\": \"18.5.1.1\",\n    \
                 \"platform\": \"{PLATFORM}\"\n  }},\n  \"connection\": {{\n    \
                 \"server\": \"localhost\",\n    \"database\": \"master\",\n    \
                 \"authentication\": \"SqlPassword\",\n    \"encryptMode\": \"mandatory\",\n    \
                 \"trustServerCertificate\": false\n  }},\n  \
                 \"startTime\": \"2026-10-03T02:40:11.483Z\",\n  \"durationMs\": 42,\n  \
                 \"executionStatus\": \"completed\",\n  \"operationOutcome\": \"succeeded\",\n  \
                 \"exitCode\": 0,\n  \"output\": []\n}}\n"
            )
        );
    }

    #[test]
    fn the_connection_adds_server_version_and_connect_time() {
        let (mut document, start) = document();
        document.connecting_at(after(start, 5));
        document.connected_at(Some("17.00.1000".to_string()), after(start, 17));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 20))
            .unwrap();
        assert!(
            rendered.contains(
                "\"encrypt\": true,\n    \"encryptMode\": \"mandatory\",\n    \
                 \"trustServerCertificate\": false,\n    \"serverVersion\": \"17.00.1000\",\n    \
                 \"connectMs\": 12\n  },"
            ),
            "{rendered}"
        );
    }

    /// Whether the connection was encrypted is a fact about a session: without
    /// one (a connection that failed, `-L`), or when the caller cannot tell,
    /// it is left out. What was asked for stays.
    #[test]
    fn encrypt_is_left_out_without_a_session_or_an_answer() {
        let (mut document, start) = document();
        let rendered = document
            .render_at("v", &connection(), 1, RunEnd::Finished, after(start, 1))
            .unwrap();
        let header = rendered.split("\"startTime\"").next().unwrap();
        assert!(!header.contains("\"encrypt\":"), "{rendered}");
        assert!(
            header.contains("\"encryptMode\": \"mandatory\""),
            "{rendered}"
        );
        assert!(
            header.contains("\"trustServerCertificate\": false"),
            "{rendered}"
        );

        document.connected_at(None, after(start, 2));
        let unknown = Connection {
            encrypt: None,
            ..connection()
        };
        let rendered = document
            .render_at("v", &unknown, 0, RunEnd::Finished, after(start, 3))
            .unwrap();
        assert!(!rendered.contains("\"encrypt\":"), "{rendered}");
        let unencrypted = Connection {
            encrypt: Some(false),
            ..connection()
        };
        let rendered = document
            .render_at("v", &unencrypted, 0, RunEnd::Finished, after(start, 3))
            .unwrap();
        assert!(rendered.contains("\"encrypt\": false"), "{rendered}");
    }

    /// Without a `connecting` call, the connection time runs from the start.
    #[test]
    fn connect_time_without_connecting_runs_from_the_start() {
        let (mut document, start) = document();
        document.connected_at(None, after(start, 9));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 9))
            .unwrap();
        assert!(rendered.contains("\"connectMs\": 9"), "{rendered}");
        assert!(!rendered.contains("serverVersion"), "{rendered}");
    }

    /// A reconnect that fails keeps the live connection and what it reported;
    /// one that succeeds reports itself.
    #[test]
    fn only_a_successful_reconnect_replaces_the_connection() {
        let (mut document, start) = document();
        document.connected_at(Some("16.00".to_string()), after(start, 5));
        document.connecting_at(after(start, 10));
        let rendered = document
            .render_at("v", &connection(), 1, RunEnd::Finished, after(start, 20))
            .unwrap();
        assert!(
            rendered.contains("\"serverVersion\": \"16.00\",\n    \"connectMs\": 5\n"),
            "{rendered}"
        );

        document.connected_at(Some("17.00".to_string()), after(start, 13));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 20))
            .unwrap();
        assert!(
            rendered.contains("\"serverVersion\": \"17.00\",\n    \"connectMs\": 3\n"),
            "{rendered}"
        );
    }

    /// A non-zero exit code fails the operation; the document names no failure
    /// category, since each error already carries what the console shows.
    #[test]
    fn a_non_zero_exit_code_fails_the_operation_without_a_category() {
        let (document, start) = document();
        let rendered = document
            .render_at("v", &connection(), 1, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(
            rendered.contains(
                "\"executionStatus\": \"completed\",\n  \"operationOutcome\": \"failed\",\n  \
                 \"exitCode\": 1,"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains("failure"), "{rendered}");
        assert!(!rendered.contains("kind"), "{rendered}");
    }

    /// A canceled run is canceled even when its exit code is 0.
    #[test]
    fn a_canceled_run_is_canceled_whatever_its_exit_code() {
        let (document, start) = document();
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Canceled, after(start, 1))
            .unwrap();
        assert!(
            rendered.contains(
                "\"executionStatus\": \"canceled\",\n  \"operationOutcome\": \"canceled\",\n  \
                 \"exitCode\": 0,"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn a_rejected_command_line_is_an_invalid_invocation() {
        let (document, start) = document();
        let rendered = document
            .render_at(
                "v",
                &Connection::default(),
                1,
                RunEnd::InvalidInvocation,
                after(start, 1),
            )
            .unwrap();
        assert!(
            rendered.contains(
                "\"executionStatus\": \"invalidInvocation\",\n  \"operationOutcome\": \"notExecuted\""
            ),
            "{rendered}"
        );
    }

    #[test]
    fn every_run_end_has_its_status_and_outcome() {
        let cases = [
            (RunEnd::Finished, 0, false, "completed", "succeeded"),
            (RunEnd::Finished, 1, false, "completed", "failed"),
            (RunEnd::Finished, -100, false, "completed", "failed"),
            // An error fails the operation, whatever the exit code.
            (RunEnd::Finished, 0, true, "completed", "failed"),
            (RunEnd::Finished, 1, true, "completed", "failed"),
            (RunEnd::Canceled, 0, false, "canceled", "canceled"),
            (RunEnd::Canceled, 1, true, "canceled", "canceled"),
            (
                RunEnd::InvalidInvocation,
                1,
                true,
                "invalidInvocation",
                "notExecuted",
            ),
        ];
        for (end, exit_code, error, status, outcome) in cases {
            assert_eq!(
                status_and_outcome(end, exit_code, error),
                (status, outcome),
                "{end:?} {exit_code} {error}"
            );
        }
    }

    /// An error element fails the operation even when the exit code is 0, as
    /// for a SQL error without `-b`; a warning does not.
    #[test]
    fn an_error_fails_the_operation_whatever_the_exit_code() {
        let outcome_of = |messages: Vec<Message>, exit_code: i32| {
            let (mut document, start) = document();
            for message in messages {
                document.add_message(message);
            }
            let rendered = document
                .render_at(
                    "v",
                    &connection(),
                    exit_code,
                    RunEnd::Finished,
                    after(start, 1),
                )
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
            (value["operationOutcome"].clone(), value["exitCode"].clone())
        };
        assert_eq!(
            outcome_of(vec![message(true, "boom")], 0),
            (serde_json::json!("failed"), serde_json::json!(0))
        );
        assert_eq!(
            outcome_of(vec![message(false, "(1 row affected)")], 0),
            (serde_json::json!("succeeded"), serde_json::json!(0))
        );
        assert_eq!(
            outcome_of(vec![], 0),
            (serde_json::json!("succeeded"), serde_json::json!(0))
        );
        assert_eq!(
            outcome_of(vec![message(true, "boom")], 1),
            (serde_json::json!("failed"), serde_json::json!(1))
        );
    }

    /// An informational message that arrives as an error never fails the
    /// operation; a real error still does, with or without one beside it.
    #[test]
    fn an_informational_message_does_not_fail_the_operation() {
        let outcome_of = |messages: Vec<Message>| {
            let (mut document, start) = document();
            for message in messages {
                document.add_message(message);
            }
            let rendered = document
                .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
            value["operationOutcome"].clone()
        };
        let warning = |state: &str, number: i32, severity: i32| Message {
            is_error: true,
            number,
            severity,
            sql_state: Some(state.to_string()),
            source: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            ..message(true, "a warning")
        };
        let succeeded = serde_json::json!("succeeded");
        let failed = serde_json::json!("failed");
        // A login's `Changed database context`: by SQLSTATE, and by class alone.
        assert_eq!(outcome_of(vec![warning("01000", 5701, 0)]), succeeded);
        let by_class = Message {
            sql_state: None,
            ..warning("01000", 5701, 10)
        };
        assert_eq!(outcome_of(vec![by_class]), succeeded);
        // The driver's own warnings, number 0.
        assert_eq!(outcome_of(vec![warning("01S00", 0, 0)]), succeeded);
        assert_eq!(outcome_of(vec![warning("01S02", 0, 0)]), succeeded);
        // `01000` without a server number is unixODBC's failure to load the
        // driver: an error.
        assert_eq!(outcome_of(vec![warning("01000", 0, 0)]), failed);
        // A real error, alone or with an informational message.
        assert_eq!(outcome_of(vec![message(true, "Invalid column")]), failed);
        assert_eq!(
            outcome_of(vec![
                Message {
                    number: 208,
                    ..message(true, "Invalid object name")
                },
                warning("01000", 5701, 10),
            ]),
            failed
        );
        assert_eq!(
            outcome_of(vec![
                warning("01S00", 0, 0),
                Message {
                    number: 208,
                    ..message(true, "Invalid object name")
                },
            ]),
            failed
        );
        // A category the host supplied makes the message an error, whatever
        // its SQLSTATE or severity say.
        for (state, number, severity) in [("01000", 5701, 10), ("01S00", 0, 0), ("01S02", 0, 0)] {
            assert_eq!(
                outcome_of(vec![Message {
                    category: Some(ErrorCategory::Authentication),
                    ..warning(state, number, severity)
                }]),
                failed,
                "{state}"
            );
        }
    }

    /// An informational message is a `message` entry even when it arrives as an
    /// error, with the identifiers it came with; an error, or a message the
    /// host gave a category, is an `error` entry. So a `succeeded` document has
    /// no `error` entry.
    #[test]
    fn an_informational_message_is_not_an_error_entry() {
        let (mut document, start) = document();
        let warning = |state: &str, number: i32| Message {
            is_error: true,
            number,
            sql_state: Some(state.to_string()),
            source: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            ..message(true, "a warning")
        };
        document.add_message(warning("01S00", 0));
        document.add_message(Message {
            category: Some(ErrorCategory::Connection),
            ..warning("01S02", 0)
        });
        document.add_message(message(true, "Invalid column"));
        document.add_message(message(false, "printed"));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        let types: Vec<_> = json["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(types, ["message", "error", "error", "message"]);
        assert_eq!(json["output"][0]["sqlState"], "01S00");
        assert_eq!(
            json["output"][0]["source"],
            "Microsoft ODBC Driver 18 for SQL Server"
        );
        assert!(json["output"][0].get("category").is_none());
    }

    /// The category an error is given, from what is known of it, by the stage
    /// that decides it (see [`ErrorCategory`]): identifiers, then context,
    /// otherwise none.
    #[test]
    fn an_error_has_a_stable_category() {
        let category_of = |connecting: bool, error: Message| {
            let (mut document, start) = document();
            if connecting {
                document.connecting_at(start);
            } else {
                document.begin_batch_at(None, start);
            }
            document.add_message(error);
            let rendered = document
                .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
                .unwrap();
            let output = output_value(&rendered);
            let error = output
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["type"] == "error" || entry["type"] == "message")
                .unwrap()
                .clone();
            error.get("category").cloned()
        };
        let driver = |state: &str, number: i32, text: &str| Message {
            source: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            sql_state: Some(state.to_string()),
            number,
            ..message(true, text)
        };
        let named = |name: &str| Some(serde_json::json!(name));

        // Stage 1, identifiers (the phase does not matter): a query timeout.
        assert_eq!(
            category_of(false, driver("HYT00", 0, "Query timeout expired")),
            named("timeout")
        );
        assert_eq!(
            category_of(true, driver("HYT00", 0, "Query timeout expired")),
            named("timeout")
        );
        // Stage 2, context, when the identifiers are silent: a SQL error from
        // a batch is a query's.
        assert_eq!(
            category_of(false, message(true, "Invalid column")),
            named("query")
        );
        // Login failures, by number, by SQLSTATE and for a driver's token failure.
        // Stage 1.
        let login = Message {
            sql_state: Some("28000".to_string()),
            number: 18456,
            ..message(true, "Login failed for user 'sa'.")
        };
        assert_eq!(category_of(true, login), named("authentication"));
        assert_eq!(
            category_of(true, driver("FA004", 0, "no token")),
            named("authentication")
        );
        // The driver manager's own warning when it cannot load the driver
        // (unixODBC: `01000`, number 0) is no informational message.
        assert_eq!(
            category_of(
                true,
                driver(
                    "01000",
                    0,
                    "[unixODBC][Driver Manager]Can't open lib 'ODBC Driver 18 for SQL Server' : file not found"
                )
            ),
            named("connection")
        );
        // Connection failures, and a login timeout (a time limit all the same).
        // Stage 1.
        assert_eq!(
            category_of(true, driver("08001", -1, "Server not found")),
            named("connection")
        );
        assert_eq!(
            category_of(false, driver("08S01", 0, "Communication link failure")),
            named("connection")
        );
        assert_eq!(
            category_of(true, driver("HYT00", 0, "Login timeout expired")),
            named("timeout")
        );
        // Stage 2: another error while connecting is the connection's.
        assert_eq!(
            category_of(true, message(true, "Cannot open database \"x\".")),
            named("connection")
        );
        // Stage 2: the driver failing while a statement runs.
        assert_eq!(
            category_of(false, driver("HY000", 0, "Unexpected")),
            named("query")
        );
        // Stage 1: a cancellation.
        assert_eq!(
            category_of(false, driver("HY008", 0, "Operation canceled")),
            named("cancellation")
        );
        // Stage 3, none: sqlcmd's own errors say nothing, in any phase, unless
        // the caller knows better.
        let own = Message {
            source: Some("Sqlcmd".to_string()),
            ..message(true, "Cannot open file")
        };
        assert_eq!(category_of(false, own.clone()), None);
        assert_eq!(category_of(true, own.clone()), None);
        let unsupported = Message {
            category: Some(ErrorCategory::UnsupportedOperation),
            ..own
        };
        assert_eq!(
            category_of(false, unsupported),
            named("unsupportedOperation")
        );
        // Stage 3, none: a message is not an error.
        assert_eq!(category_of(false, message(false, "PRINT")), None);
        // Stage 3, none: the driver's own error before any batch or connect.
        assert_eq!(category_of_idle(driver("HY000", 0, "Unexpected")), None);
    }

    /// An error with no phase known (no connect, no batch).
    fn category_of_idle(error: Message) -> Option<serde_json::Value> {
        let (mut document, start) = document();
        document.add_message(error);
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        output_value(&rendered)[0].get("category").cloned()
    }

    /// SQL Server accepts the login but cannot open the database: the driver
    /// returns 18456 with 4060 or 4064, in either order. The refusal is not
    /// about the credentials, as the diagnose report also has it, and a
    /// refusal of a later attempt still is.
    #[test]
    fn a_refusal_with_a_database_error_is_the_connections_in_either_order() {
        let login = || Message {
            sql_state: Some("28000".to_string()),
            number: 18456,
            ..message(true, "Login failed for user 'sa'.")
        };
        let database = |number: i32| Message {
            sql_state: Some("42000".to_string()),
            number,
            ..message(
                true,
                "Cannot open database \"nosuchdb\" requested by the login.",
            )
        };
        let categories = |messages: Vec<Message>| {
            let (mut document, start) = document();
            for (attempt, batch) in messages.into_iter().enumerate() {
                if attempt == 0 {
                    document.connecting_at(start);
                }
                document.add_message(batch);
            }
            let rendered = document
                .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
                .unwrap();
            output_value(&rendered)
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["category"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        };
        for number in [4060, 4064] {
            assert_eq!(
                categories(vec![login(), database(number)]),
                ["connection", "connection"],
                "{number}"
            );
            assert_eq!(
                categories(vec![database(number), login()]),
                ["connection", "connection"],
                "{number}"
            );
        }
        // Without a database error the refusal is the credentials'.
        assert_eq!(categories(vec![login()]), ["authentication"]);

        // A category the host supplied stands, in either order.
        let supplied = || Message {
            category: Some(ErrorCategory::Authentication),
            ..login()
        };
        assert_eq!(
            categories(vec![supplied(), database(4060)]),
            ["authentication", "connection"]
        );
        assert_eq!(
            categories(vec![database(4060), supplied()]),
            ["connection", "authentication"]
        );

        // A new attempt starts over: the earlier one's database error does
        // not change a later refusal.
        let (mut document, start) = document();
        document.connecting_at(start);
        document.add_message(database(4060));
        document.connecting_at(after(start, 1));
        document.add_message(login());
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 2))
            .unwrap();
        assert_eq!(output_value(&rendered)[1]["category"], "authentication");
    }

    /// A message that only informs (a login's `Changed database context…`) is
    /// not given a class, even if it is recorded as an error.
    #[test]
    fn an_informational_message_has_no_category() {
        let (mut document, start) = document();
        document.connecting_at(start);
        document.add_message(Message {
            number: 5701,
            severity: 10,
            sql_state: Some("01000".to_string()),
            ..message(true, "Changed database context to 'master'.")
        });
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(output_value(&rendered)[0].get("category").is_none());
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["operationOutcome"], "succeeded");
        assert_eq!(value["exitCode"], 0);
    }

    /// Strict encryption validates the certificate whatever `-C` asked, so
    /// the document never reports it as trusted, as the diagnose report does.
    #[test]
    fn strict_encryption_reports_the_certificate_as_validated() {
        for (mode, trusted, reported) in [
            ("strict", true, false),
            ("strict", false, false),
            ("mandatory", true, true),
            ("optional", true, true),
        ] {
            let (document, start) = document();
            let rendered = document
                .render_at(
                    "v",
                    &Connection {
                        encrypt_mode: Some(mode.to_string()),
                        trust_server_certificate: Some(trusted),
                        ..connection()
                    },
                    0,
                    RunEnd::Finished,
                    after(start, 1),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(
                parsed["connection"]["trustServerCertificate"], reported,
                "{mode} {trusted}"
            );
        }
    }

    /// An error of sqlcmd's own after a reconnect that failed, with no batch
    /// in between (an unreadable `:r` file), is not a connection error; the
    /// driver's own error for the next attempt still is.
    #[test]
    fn a_sqlcmd_error_after_a_failed_reconnect_is_not_the_connections() {
        let (mut document, start) = document();
        document.connected_at(None, after(start, 1));
        document.connecting_at(after(start, 2));
        document.add_message(Message {
            source: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            ..message(true, "Cannot open database \"x\".")
        });
        document.add_message(Message {
            source: Some("Sqlcmd".to_string()),
            ..message(
                true,
                "Sqlcmd: Error: Error occurred while opening or operating on file x.sql",
            )
        });
        let rendered = document
            .render_at("v", &connection(), 1, RunEnd::Finished, after(start, 4))
            .unwrap();
        let output = output_value(&rendered);
        assert_eq!(output[0]["category"], "connection", "{rendered}");
        assert!(output[1].get("category").is_none(), "{rendered}");
    }

    /// A batch runs on the live connection: an error after a reconnect that
    /// failed is the batch's, not the connection's.
    #[test]
    fn a_batch_after_a_failed_reconnect_has_query_errors() {
        let (mut document, start) = document();
        document.connected_at(None, after(start, 1));
        document.connecting_at(after(start, 2));
        document.begin_batch_at(None, after(start, 3));
        document.add_message(message(true, "boom"));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 4))
            .unwrap();
        assert!(rendered.contains("\"category\": \"query\""), "{rendered}");
    }
    #[test]
    fn renders_batches_result_sets_counts_and_messages_in_order() {
        let (mut document, start) = document();
        document.begin_batch_at(Some("SELECT id FROM t".to_string()), after(start, 1));
        document
            .begin_result_set(vec![column("id"), column("name")])
            .unwrap();
        document
            .add_row(vec![Some("1".to_string()), Some("a".to_string())])
            .unwrap();
        document.add_row(vec![Some("2".to_string()), None]).unwrap();
        document.end_result_set(Some(2)).unwrap();
        document.end_batch_at(after(start, 5));
        document.begin_batch_at(None, after(start, 6));
        document.add_rows_affected(3);
        document.add_message(Message {
            line: Some(2),
            procedure: Some("p".to_string()),
            ..message(true, "boom")
        });
        document.end_batch_at(after(start, 13));

        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 20))
            .unwrap();
        assert_eq!(
            output_value(&rendered),
            serde_json::json!([
                { "type": "batch", "index": 1, "durationMs": 4, "text": "SELECT id FROM t" },
                {
                    "type": "resultSet",
                    "columns": [
                        { "ordinal": 0, "name": "id", "driverType": "int" },
                        { "ordinal": 1, "name": "name", "driverType": "int" }
                    ],
                    "rows": [["1", "a"], ["2", null]],
                    "rowsAffected": 2
                },
                { "type": "batch", "index": 2, "durationMs": 7 },
                { "type": "rowsAffected", "count": 3 },
                {
                    "type": "error", "number": 50000, "severity": 16, "state": 1,
                    "procedure": "p", "line": 2, "category": "query", "text": "boom"
                }
            ])
        );
        // Keys follow the contract's order, not alphabetical order.
        assert!(
            output(&rendered).contains(
                "\"type\": \"error\",\n      \"number\": 50000,\n      \"severity\": 16,\n      \
                 \"state\": 1,\n      \"procedure\": \"p\",\n      \"line\": 2,\n      \
                 \"category\": \"query\",\n      \"text\": \"boom\"\n    }"
            ),
            "{rendered}"
        );
    }

    /// Each row and each column description is on one line; everything else
    /// is indented.
    #[test]
    fn rows_and_column_descriptions_are_one_per_line() {
        let (mut document, start) = document();
        document
            .begin_result_set(vec![column("id"), Column::default()])
            .unwrap();
        document.add_row(vec![Some("1".to_string()), None]).unwrap();
        document
            .add_row(vec![Some("2".to_string()), Some("b".to_string())])
            .unwrap();
        document.end_result_set(Some(2)).unwrap();
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert_eq!(
            output(&rendered),
            "[\n    {\n      \"type\": \"resultSet\",\n      \"columns\": [\n        \
             { \"ordinal\": 0, \"name\": \"id\", \"driverType\": \"int\" },\n        \
             { \"ordinal\": 1, \"name\": null }\n      ],\n      \"rows\": [\n        \
             [\"1\", null],\n        [\"2\", \"b\"]\n      ],\n      \"rowsAffected\": 2\n    }\n  ]\n}\n"
        );
    }
    /// Messages and errors carry what the console shows for them, in its
    /// order: an error SQL Server sent its header (Msg, Level, State, Server,
    /// Procedure, Line) and text, one the driver raised its source and text, a
    /// message its text. The SQLSTATE, which the console does not show, is not
    /// written.
    #[test]
    fn messages_and_errors_carry_what_the_console_shows() {
        let (mut document, start) = document();
        document.add_message(Message {
            is_error: true,
            number: 18456,
            severity: 14,
            state: 1,
            server: Some("db01".to_string()),
            line: Some(1),
            text: "Login failed for user 'sa'.".to_string(),
            ..Message::default()
        });
        document.add_message(Message {
            is_error: true,
            source: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            text: "TCP Provider: No connection could be made.".to_string(),
            ..Message::default()
        });
        document.add_message(Message {
            is_error: false,
            number: 0,
            severity: 0,
            state: 1,
            server: Some("db01".to_string()),
            text: "hello".to_string(),
            ..Message::default()
        });
        let rendered = document
            .render_at("v", &connection(), 1, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert_eq!(
            output(&rendered),
            "[\n    {\n      \"type\": \"error\",\n      \"number\": 18456,\n      \"severity\": 14,\n      \
             \"state\": 1,\n      \"server\": \"db01\",\n      \"line\": 1,\n      \
             \"category\": \"authentication\",\n      \
             \"text\": \"Login failed for user 'sa'.\"\n    },\n    \
             {\n      \"type\": \"error\",\n      \
             \"source\": \"Microsoft ODBC Driver 18 for SQL Server\",\n      \
             \"text\": \"TCP Provider: No connection could be made.\"\n    },\n    \
             {\n      \"type\": \"message\",\n      \"text\": \"hello\"\n    }\n  ]\n}\n"
        );
    }

    /// An informational message is its text, as the console prints it: a
    /// RAISERROR message's number, procedure and line are not shown there,
    /// and are not written either.
    #[test]
    fn an_informational_message_is_its_text() {
        let (mut document, start) = document();
        document.add_message(Message {
            is_error: false,
            number: 50000,
            severity: 0,
            state: 3,
            server: Some("db01".to_string()),
            procedure: Some("usp_report".to_string()),
            line: Some(12),
            text: "rows checked".to_string(),
            ..Message::default()
        });
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert_eq!(
            output(&rendered),
            "[\n    {\n      \"type\": \"message\",\n      \"text\": \"rows checked\"\n    }\n  ]\n}\n"
        );
    }

    /// A batch still running when the document is rendered (the run stopped
    /// inside it) is timed up to the render.
    #[test]
    fn a_running_batch_is_timed_to_the_render() {
        let (mut document, start) = document();
        document.begin_batch_at(None, after(start, 10));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 25))
            .unwrap();
        assert!(
            rendered.contains("\"index\": 1,\n      \"durationMs\": 15\n"),
            "{rendered}"
        );
    }

    /// Starting a batch ends the one before it, and indexes count up from 1.
    #[test]
    fn a_new_batch_ends_the_previous_one() {
        let (mut document, start) = document();
        document.begin_batch_at(None, after(start, 0));
        document.begin_batch_at(None, after(start, 8));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 9))
            .unwrap();
        assert!(
            rendered.contains("\"index\": 1,\n      \"durationMs\": 8\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\"index\": 2,\n      \"durationMs\": 1\n"),
            "{rendered}"
        );
    }

    #[test]
    fn ending_no_batch_does_nothing() {
        let (mut document, start) = document();
        document.end_batch_at(after(start, 1));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(rendered.ends_with("\"output\": []\n}\n"), "{rendered}");
    }

    #[test]
    fn statistics_belong_to_the_latest_batch_even_after_it_ends() {
        let (mut document, start) = document();
        let statistics = BatchStatistics {
            packet_size: Some(4096),
            transactions: 3,
            total_ms: 1,
            average_ms: 1.0,
            per_second: 1000.0,
        };
        assert_eq!(
            document.set_batch_statistics(statistics),
            Err(FormatError::NoBatch)
        );
        document.begin_batch(None);
        document.end_batch();
        document.set_batch_statistics(statistics).unwrap();
        document.begin_batch(None);
        document.end_batch();
        document
            .set_batch_statistics(BatchStatistics {
                packet_size: None,
                transactions: 1,
                ..statistics
            })
            .unwrap();
        document.begin_batch(None);
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            json["output"][0]["statistics"],
            serde_json::json!({
                "packetSize":4096, "transactions":3, "totalMs":1, "averageMs":1.0, "perSecond":1000.0
            })
        );
        assert!(json["output"][1]["statistics"]["packetSize"].is_null());
        assert_eq!(json["output"][1]["statistics"]["transactions"], 1);
        assert!(json["output"][2].get("statistics").is_none());
    }

    #[test]
    fn statistics_reject_invalid_numbers_without_changing_the_batch() {
        let (mut document, start) = document();
        document.begin_batch(None);
        let statistics = BatchStatistics {
            packet_size: None,
            transactions: 1,
            total_ms: 1,
            average_ms: 1.0,
            per_second: 1000.0,
        };
        assert_eq!(
            document.set_batch_statistics(BatchStatistics {
                transactions: 0,
                ..statistics
            }),
            Err(FormatError::InvalidStatistics)
        );
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            assert_eq!(
                document.set_batch_statistics(BatchStatistics {
                    average_ms: value,
                    ..statistics
                }),
                Err(FormatError::InvalidStatistics)
            );
            assert_eq!(
                document.set_batch_statistics(BatchStatistics {
                    per_second: value,
                    ..statistics
                }),
                Err(FormatError::InvalidStatistics)
            );
        }
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(!rendered.contains("statistics"));
    }

    /// Under `SET NOCOUNT ON` a result set has no count.
    #[test]
    fn a_result_set_without_a_count_has_no_rows_affected() {
        let (mut document, start) = document();
        document.begin_result_set(vec![column("v")]).unwrap();
        document.end_result_set(None).unwrap();
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(!rendered.contains("rowsAffected"), "{rendered}");
        assert!(rendered.contains("\"rows\": []\n    }"), "{rendered}");
    }

    /// A result set must be ended before the next one starts; otherwise the
    /// first could never get its count.
    #[test]
    fn a_result_set_cannot_start_while_one_is_open() {
        let (mut document, _) = document();
        document.begin_result_set(vec![column("a")]).unwrap();
        assert_eq!(
            document.begin_result_set(vec![column("b")]),
            Err(FormatError::ResultSetOpen)
        );
        // The rejected call closed the open set: rows that follow are not put
        // in it, and the next result set can start.
        assert_eq!(
            document.add_row(vec![Some("1".to_string())]),
            Err(FormatError::NoResultSet)
        );
        assert_eq!(
            document.end_result_set(Some(1)),
            Err(FormatError::NoResultSet)
        );
        document.begin_result_set(vec![column("b")]).unwrap();
    }

    /// A result set left open when the next batch starts keeps its rows but
    /// takes none of the new batch's rows or its count.
    #[test]
    fn a_new_batch_closes_an_open_result_set() {
        let (mut document, start) = document();
        document.begin_batch(Some("first".to_string()));
        document.begin_result_set(vec![column("a")]).unwrap();
        document.add_row(vec![Some("1".to_string())]).unwrap();
        document.begin_batch(Some("second".to_string()));
        assert_eq!(
            document.add_row(vec![Some("2".to_string())]),
            Err(FormatError::NoResultSet)
        );
        assert_eq!(
            document.end_result_set(Some(99)),
            Err(FormatError::NoResultSet)
        );
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(rendered.contains("[\"1\"]"), "{rendered}");
        assert!(!rendered.contains("\"2\""), "{rendered}");
        assert!(!rendered.contains("rowsAffected"), "{rendered}");
    }

    #[test]
    fn ending_a_result_set_closes_it() {
        let (mut document, _) = document();
        document.begin_result_set(vec![column("v")]).unwrap();
        document.end_result_set(Some(0)).unwrap();
        assert_eq!(
            document.add_row(vec![Some("1".to_string())]),
            Err(FormatError::NoResultSet)
        );
        assert_eq!(
            document.end_result_set(Some(0)),
            Err(FormatError::NoResultSet)
        );
    }

    /// SQL `NULL` and the string "NULL" must stay distinguishable.
    #[test]
    fn null_is_json_null_and_the_string_null_is_a_string() {
        let (mut document, start) = document();
        document.begin_result_set(vec![column("v")]).unwrap();
        document.add_row(vec![None]).unwrap();
        document.add_row(vec![Some("NULL".to_string())]).unwrap();
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert_eq!(
            output_value(&rendered)[0]["rows"],
            serde_json::json!([[null], ["NULL"]]),
            "{rendered}"
        );
    }

    #[test]
    fn unknown_connection_fields_are_null_or_left_out() {
        let (document, start) = document();
        let rendered = document
            .render_at(
                "v",
                &Connection::default(),
                0,
                RunEnd::Finished,
                after(start, 1),
            )
            .unwrap();
        assert!(rendered.contains("\"server\": null"));
        assert!(!rendered.contains("\"database\""), "{rendered}");
        assert!(!rendered.contains("\"user\""), "{rendered}");
        assert!(rendered.contains("\"authentication\": null\n  },"));
    }

    /// The user of a SQL login follows the authentication; an error's text has
    /// no stray whitespace around it.
    #[test]
    fn a_sql_login_names_its_user_and_error_text_is_trimmed() {
        let (mut document, start) = document();
        document.add_message(message(true, " Driver's SQLSetConnectAttr failed\r\n"));
        document.add_message(message(false, " kept as it is "));
        let with_user = Connection {
            user: Some("app".to_string()),
            ..connection()
        };
        let rendered = document
            .render_at("v", &with_user, 1, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(
            rendered.contains("\"authentication\": \"SqlPassword\",\n    \"user\": \"app\","),
            "{rendered}"
        );
        let output = output_value(&rendered);
        assert_eq!(output[0]["text"], "Driver's SQLSetConnectAttr failed");
        assert_eq!(output[1]["text"], " kept as it is ");
    }

    /// Quotes, backslashes and control characters are escaped (RFC 8259);
    /// everything else, non-ASCII included, is written as is.
    #[test]
    fn strings_are_escaped() {
        let (mut document, start) = document();
        document.add_message(message(
            false,
            "q\"b\\n\nr\rt\tb\u{08}f\u{0C}c\u{01}é\u{1F600}",
        ));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(
            rendered.contains("\"text\": \"q\\\"b\\\\n\\nr\\rt\\tb\\bf\\fc\\u0001é\u{1F600}\""),
            "{rendered}"
        );
    }

    /// A discovery is one `serverList` entry, one server per line: empty,
    /// one, or several; the connection stays as the caller supplies it.
    #[test]
    fn a_server_list_is_one_entry_with_one_server_per_line() {
        for (servers, expected) in [
            (
                vec![],
                "[\n    {\n      \"type\": \"serverList\",\n      \"servers\": []\n    }\n  ]\n}\n",
            ),
            (
                vec!["HOST1"],
                "[\n    {\n      \"type\": \"serverList\",\n      \"servers\": [\n        \"HOST1\"\n      ]\n    }\n  ]\n}\n",
            ),
            (
                vec!["HOST1", "HOST2\\INST"],
                "[\n    {\n      \"type\": \"serverList\",\n      \"servers\": [\n        \"HOST1\",\n        \
                 \"HOST2\\\\INST\"\n      ]\n    }\n  ]\n}\n",
            ),
        ] {
            let (mut document, start) = document();
            document.add_server_list(servers.into_iter().map(str::to_string).collect());
            let rendered = document
                .render_at(
                    "v",
                    &Connection::default(),
                    0,
                    RunEnd::Finished,
                    after(start, 1),
                )
                .unwrap();
            assert_eq!(output(&rendered), expected);
            assert!(rendered.contains("\"server\": null"), "{rendered}");
            assert!(!rendered.contains("connectMs"), "{rendered}");
        }
    }

    /// Order and duplicates are kept, empty names pass through, and each name
    /// is escaped as any string is; non-ASCII, including a surrogate pair, is
    /// written as is.
    #[test]
    fn server_names_keep_their_order_and_are_escaped() {
        let names = [
            "Ünïcode",
            "B",
            "B",
            "",
            "q\"b\\n\nr\u{01}",
            "日本語\u{1F600}",
            "HOST\\INST",
        ];
        let (mut document, start) = document();
        document.add_server_list(names.iter().map(ToString::to_string).collect());
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert!(
            output(&rendered).contains(
                "        \"Ünïcode\",\n        \"B\",\n        \"B\",\n        \"\",\n        \
                 \"q\\\"b\\\\n\\nr\\u0001\",\n        \"日本語\u{1F600}\",\n        \
                 \"HOST\\\\INST\"\n      ]"
            ),
            "{rendered}"
        );
        assert_eq!(
            output_value(&rendered),
            serde_json::json!([{ "type": "serverList", "servers": names }])
        );
    }

    /// The entry takes its place among the others as they began, is not a
    /// batch or a result set, and disturbs neither an open result set nor the
    /// running batch.
    #[test]
    fn a_server_list_takes_its_place_among_the_other_entries() {
        let (mut document, start) = document();
        document.add_message(message(true, "first"));
        document.begin_batch_at(None, after(start, 1));
        document.begin_result_set(vec![column("id")]).unwrap();
        document.add_server_list(vec!["A".to_string()]);
        document.add_row(vec![Some("1".to_string())]).unwrap();
        document.end_result_set(Some(1)).unwrap();
        document.add_server_list(vec![]);
        document.end_batch_at(after(start, 5));
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 6))
            .unwrap();
        let kinds: Vec<_> = output_value(&rendered)
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            kinds,
            ["error", "batch", "resultSet", "serverList", "serverList"]
        );
        let entries = output_value(&rendered);
        assert_eq!(entries[1]["index"], 1);
        assert_eq!(entries[1]["durationMs"], 4);
        assert_eq!(entries[2]["rows"], serde_json::json!([["1"]]));
        assert_eq!(entries[3]["servers"], serde_json::json!(["A"]));
        assert_eq!(entries[4]["servers"], serde_json::json!([]));
    }

    /// A failed discovery has no `serverList`: its errors and the exit code
    /// are all the document says, next to one that found servers, whole.
    #[test]
    fn a_failed_discovery_is_only_errors() {
        let (mut ok, start) = document();
        ok.add_server_list(vec!["HOST1".to_string(), "HOST2\\INST".to_string()]);
        let rendered = ok
            .render_at(
                "18.7",
                &Connection::default(),
                0,
                RunEnd::Finished,
                after(start, 3),
            )
            .unwrap();
        assert_eq!(
            rendered,
            format!(
                "{{\n  \"contractVersion\": \"1.0\",\n  \"sqlcmd\": {{\n    \"version\": \"18.7\",\n    \
                 \"platform\": \"{PLATFORM}\"\n  }},\n  \"connection\": {{\n    \
                 \"server\": null,\n    \
                 \"authentication\": null\n  }},\n  \
                 \"startTime\": \"2026-10-03T02:40:11.483Z\",\n  \"durationMs\": 3,\n  \
                 \"executionStatus\": \"completed\",\n  \"operationOutcome\": \"succeeded\",\n  \
                 \"exitCode\": 0,\n  \"output\": [\n    {{\n      \"type\": \"serverList\",\n      \
                 \"servers\": [\n        \"HOST1\",\n        \"HOST2\\\\INST\"\n      ]\n    }}\n  ]\n}}\n"
            )
        );

        let (mut failed, start) = document();
        failed.add_message(Message {
            is_error: true,
            source: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            text: "Unable to browse for servers.".to_string(),
            ..Message::default()
        });
        let rendered = failed
            .render_at(
                "18.7",
                &Connection::default(),
                1,
                RunEnd::Finished,
                after(start, 3),
            )
            .unwrap();
        assert!(!rendered.contains("serverList"), "{rendered}");
        assert!(
            rendered.contains(
                "\"executionStatus\": \"completed\",\n  \"operationOutcome\": \"failed\",\n  \
                 \"exitCode\": 1,\n  \"output\": [\n    {\n      \"type\": \"error\",\n      \
                 \"source\": \"Microsoft ODBC Driver 18 for SQL Server\",\n      \
                 \"text\": \"Unable to browse for servers.\"\n    }\n  ]\n}\n"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn a_row_before_any_result_set_is_rejected() {
        let (mut document, _) = document();
        assert_eq!(
            document.add_row(vec![Some("1".to_string())]),
            Err(FormatError::NoResultSet)
        );
    }

    #[test]
    fn a_row_with_the_wrong_value_count_is_rejected() {
        let (mut document, _) = document();
        document
            .begin_result_set(vec![column("a"), column("b")])
            .unwrap();
        assert_eq!(
            document.add_row(vec![Some("1".to_string())]),
            Err(FormatError::ColumnCountMismatch {
                expected: 2,
                actual: 1
            })
        );
    }

    /// A message can arrive while a result set's rows are still being read;
    /// later rows still belong to that result set.
    #[test]
    fn rows_after_a_message_stay_in_their_result_set() {
        let (mut document, start) = document();
        document.begin_result_set(vec![column("v")]).unwrap();
        document.add_row(vec![Some("1".to_string())]).unwrap();
        document.add_message(message(false, "warning"));
        document.add_row(vec![Some("2".to_string())]).unwrap();
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        let output = output_value(&rendered);
        assert_eq!(
            output[0]["rows"],
            serde_json::json!([["1"], ["2"]]),
            "{rendered}"
        );
        assert_eq!(output[1]["text"], "warning", "{rendered}");
    }

    /// Enough rows for several full segments, one row longer than a segment and
    /// a message among them, and another result set after them.
    #[test]
    fn rows_keep_their_order_across_segments() {
        let (mut document, start) = document();
        document
            .begin_result_set(vec![column("n"), column("text")])
            .unwrap();
        let mut lines = Vec::new();
        for n in 0..4_000 {
            let text = if n == 1_500 {
                "y".repeat(SEGMENT_BYTES)
            } else {
                "x".repeat(1_000)
            };
            lines.push(format!("        [\"{n}\", \"{text}\"]"));
            document
                .add_row(vec![Some(n.to_string()), Some(text)])
                .unwrap();
            if n == 2_000 {
                document.add_message(message(false, "warning"));
            }
        }
        document.end_result_set(Some(4_000)).unwrap();
        document.begin_result_set(vec![column("v")]).unwrap();
        document.add_row(vec![Some("last".to_string())]).unwrap();

        let segments = segments(&document.output[0]).iter();
        let sizes: Vec<_> = segments.map(String::capacity).collect();
        let full = sizes.iter().filter(|size| **size == SEGMENT_BYTES).count();
        let longer = sizes.iter().filter(|size| **size > SEGMENT_BYTES).count();
        assert!(full >= 2 && longer == 1, "{sizes:?}");
        // The row longer than a segment has one of its own length.
        assert!(
            sizes.iter().all(|size| *size < 2 * SEGMENT_BYTES),
            "{sizes:?}"
        );
        assert!(document.line.capacity() <= SEGMENT_BYTES);

        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        let expected = format!(
            r#"[
    {{
      "type": "resultSet",
      "columns": [
        {{ "ordinal": 0, "name": "n", "driverType": "int" }},
        {{ "ordinal": 1, "name": "text", "driverType": "int" }}
      ],
      "rows": [
{}
      ],
      "rowsAffected": 4000
    }},
    {{
      "type": "message",
      "text": "warning"
    }},
    {{
      "type": "resultSet",
      "columns": [
        {{ "ordinal": 0, "name": "v", "driverType": "int" }}
      ],
      "rows": [
        ["last"]
      ]
    }}
  ]
}}
"#,
            lines.join(",\n")
        );
        // Not assert_eq, which would print megabytes.
        assert!(
            output(&rendered) == expected,
            "{} bytes, expected {}",
            output(&rendered).len(),
            expected.len()
        );
    }

    /// A script can have thousands of small result sets, so none may reserve
    /// much more than its text takes.
    #[test]
    fn small_result_sets_reserve_little_memory() {
        let (mut document, _) = document();
        document.begin_result_set(vec![column("v")]).unwrap();
        for count in 1..=100 {
            document.add_row(vec![Some("1".to_string())]).unwrap();
            let segments = segments(&document.output[0]);
            let used: usize = segments.iter().map(String::len).sum();
            let reserved: usize = segments.iter().map(String::capacity).sum();
            assert_eq!(used, count * "[\"1\"]\n".len());
            assert!(reserved < 2 * used, "{count} rows: {reserved} for {used}");
        }
        // The segments grow, so that they stay few as well.
        assert!(segments(&document.output[0]).len() < 10);

        document.end_result_set(None).unwrap();
        let last = segments(&document.output[0]).last().unwrap();
        assert_eq!(last.capacity(), last.len());
    }

    /// The C boundary turns a panic into a status, after which the document can
    /// still be used, so part of a row must not end up in the next one.
    #[test]
    fn a_row_starts_without_what_a_failed_one_left() {
        let (mut document, _) = document();
        document.begin_result_set(vec![column("v")]).unwrap();
        document.line.extend_from_slice(b"[\"unfinished");
        document.add_row(vec![Some("1".to_string())]).unwrap();
        assert_eq!(segments(&document.output[0]), ["[\"1\"]\n"]);
    }

    /// `FOR JSON` output is ordinary rows: one string per row the server sent,
    /// not parsed, combined or embedded, and counted like any result set.
    #[test]
    fn for_json_output_is_ordinary_string_rows() {
        let (mut document, start) = document();
        document
            .begin_result_set(vec![Column {
                name: Some("JSON_F52E2B61-18A1-11d1-B105-00805F49916B".to_string()),
                driver_type: Some("nvarchar".to_string()),
                ..Column::default()
            }])
            .unwrap();
        document
            .add_row(vec![Some("[{\"col1\":1,\"col2\":\"al".to_string())])
            .unwrap();
        document.add_row(vec![Some("pha\"}]".to_string())]).unwrap();
        document.end_result_set(Some(2)).unwrap();
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        let result_set = &output_value(&rendered)[0];
        assert_eq!(
            result_set["rows"],
            serde_json::json!([["[{\"col1\":1,\"col2\":\"al"], ["pha\"}]"]]),
            "{rendered}"
        );
        assert_eq!(result_set["rowsAffected"], 2, "{rendered}");
    }

    /// Columns carry `ordinal` and `name` always (`null` when unnamed), and the
    /// rest only when the driver exposed it, unchanged.
    #[test]
    fn columns_are_described_as_the_driver_describes_them() {
        let (mut document, start) = document();
        document
            .begin_result_set(vec![
                Column {
                    name: Some("value".to_string()),
                    driver_type: Some("nvarchar".to_string()),
                    size: Some(20),
                    nullable: Some(false),
                    ..Column::default()
                },
                Column {
                    name: Some("value".to_string()),
                    driver_type: Some("int identity".to_string()),
                    precision: Some(10),
                    scale: Some(0),
                    nullable: Some(true),
                    ..Column::default()
                },
                Column::default(),
            ])
            .unwrap();
        let rendered = document
            .render_at("v", &connection(), 0, RunEnd::Finished, after(start, 1))
            .unwrap();
        assert_eq!(
            output_value(&rendered)[0]["columns"],
            serde_json::json!([
                { "ordinal": 0, "name": "value", "driverType": "nvarchar", "size": 20, "nullable": false },
                {
                    "ordinal": 1, "name": "value", "driverType": "int identity",
                    "precision": 10, "scale": 0, "nullable": true
                },
                { "ordinal": 2, "name": null }
            ]),
            "{rendered}"
        );
        // Absent metadata is left out, not written as null.
        assert!(!rendered.contains("\"size\": null"), "{rendered}");
    }
    #[test]
    fn timestamps_are_utc_with_milliseconds() {
        assert_eq!(utc_timestamp(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_timestamp(START_UNIX_MS), "2026-10-03T02:40:11.483Z");
        // Leap day, and the last millisecond of a century leap year.
        assert_eq!(utc_timestamp(1_709_164_800_007), "2024-02-29T00:00:00.007Z");
        assert_eq!(utc_timestamp(978_307_199_999), "2000-12-31T23:59:59.999Z");
        // Before the epoch, the sign is kept: one second, and a day and a
        // half, before 1970.
        assert_eq!(utc_timestamp_signed(-1000), "1969-12-31T23:59:59.000Z");
        assert_eq!(
            utc_timestamp_signed(-129_600_001),
            "1969-12-30T11:59:59.999Z"
        );
        assert_eq!(
            utc_timestamp_signed(-2_208_988_800_000),
            "1900-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn the_platform_is_the_targets_runtime_identifier() {
        // Spelled out per target, independently of platform(), so a wrong
        // mapping that is still a valid identifier fails here. Targets outside
        // the supported matrix get their operating system's placeholder.
        let expected = if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            "win-x64"
        } else if cfg!(all(target_os = "windows", target_arch = "x86")) {
            "win-x86"
        } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
            "win-arm64"
        } else if cfg!(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_env = "musl"
        )) {
            "linux-musl-x64"
        } else if cfg!(all(
            target_os = "linux",
            target_arch = "aarch64",
            target_env = "musl"
        )) {
            "linux-musl-arm64"
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            "linux-x64"
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            "linux-arm64"
        } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            "osx-x64"
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            "osx-arm64"
        } else if cfg!(target_os = "windows") {
            "win"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else if cfg!(target_os = "macos") {
            "osx"
        } else {
            "unknown"
        };
        assert_eq!(PLATFORM, expected);
    }
}
