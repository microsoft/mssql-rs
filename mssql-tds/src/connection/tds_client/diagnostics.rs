// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

impl TdsClient {
    /// Returns a clone of all [`ReturnValue`]s collected during the current
    /// batch — output parameters and UDF return values.
    ///
    /// Values accumulate as the token stream is read; call this after the
    /// result set is fully consumed (e.g. after [`close_query()`](Self::close_query)
    /// or after [`advance_to_rows()`](Self::advance_to_rows) returns `false`).
    pub fn get_return_values(&self) -> Vec<ReturnValue> {
        self.return_values.clone()
    }

    /// Moves the return values out, for a MARS request that keeps them after
    /// its session client is gone.
    pub(crate) fn take_return_values(&mut self) -> Vec<ReturnValue> {
        std::mem::take(&mut self.return_values)
    }

    /// Validates a DONE's error flag against the statement error it completes.
    ///
    /// A DONE carrying the error flag is normally a protocol violation: under
    /// [`BatchErrorMode::Abort`] the ERROR token that explains it drains the rest
    /// of the response, so the main loop never sees that DONE. Under
    /// [`BatchErrorMode::Continue`] the error is returned without draining, so the
    /// DONEs completing the failed statement are read on the next call and must
    /// be accepted.
    ///
    /// One error can be reflected at two levels — the failing statement's
    /// DONEINPROC and the enclosing procedure's DONEPROC — so the allowance
    /// survives a DONEINPROC and is spent by the DONEPROC or plain DONE that
    /// closes the chain, or ends when the next result set begins. Spending it on
    /// the DONEINPROC would report the DONEPROC as unpaired and retire a healthy
    /// connection; keeping it past the closing DONE would let it excuse an
    /// unrelated error-flagged DONE later.
    pub(super) fn validate_done_error(
        &mut self,
        done: &DoneToken,
        is_done_in_proc: bool,
    ) -> TdsResult<()> {
        let completes_returned_error = self.statement_error_completion_pending;
        if !is_done_in_proc {
            self.statement_error_completion_pending = false;
        }
        if done.has_error() && !completes_returned_error {
            return Err(crate::error::Error::ProtocolError(
                "Server reported error in DONE token without preceding ERROR token".to_string(),
            ));
        }
        Ok(())
    }

    /// Whether this ERROR token is returned with the rest of the batch left
    /// readable, rather than draining the batch.
    ///
    /// A fatal error (severity >= [`FATAL_ERROR_SEVERITY`]) ends the session
    /// server-side, so it always takes the draining path and closes the batch,
    /// even under [`BatchErrorMode::Continue`].
    pub(super) fn continues_after(&self, error_token: &crate::token::tokens::ErrorToken) -> bool {
        self.batch_error_mode == BatchErrorMode::Continue
            && error_token.severity < FATAL_ERROR_SEVERITY
    }

    /// Builds the error returned for a failed statement under
    /// [`BatchErrorMode::Continue`] between results, leaving the reader just past
    /// its ERROR tokens (the first token after them is parked for the next call).
    ///
    /// The batch is marked open because the response still has unread tokens —
    /// at least the DONE that completes the failed statement. Without this, an
    /// error on the batch's first statement (which comes before any result
    /// boundary has opened it) would read as a closed batch, and the next
    /// command would start reading this one's leftovers.
    pub(super) fn statement_error_keeping_batch_open(
        &mut self,
        errors: Vec<SqlErrorInfo>,
    ) -> crate::error::Error {
        self.execution_context.set_has_open_batch(true);
        self.statement_error_completion_pending = true;
        self.failed_statement_done_pending = true;
        // The client is positioned on the failure, not on the previous result:
        // nothing from it may still describe the current position. The metadata
        // would let `on_rows` report the old row set and `advance` drain it again;
        // the DONEINPROC flag would let `complete_current_result` settle an RPC
        // terminator over the failed statement's own completion tokens. The
        // failed statement has no count, as msodbcsql's `OnMessage` resets it.
        self.current_metadata = None;
        self.current_result_set_has_been_read_till_end = true;
        self.current_result_ended_with_done_in_proc = false;
        self.last_result_row_count = None;
        self.last_rows_affected = -1;
        crate::error::Error::from_sql_errors(errors)
    }

    /// Ends a [`BatchErrorMode::Continue`] walk whose response can no longer be
    /// read — a transport, decode or protocol failure, or a bound exceeded — and
    /// returns the error to report.
    ///
    /// Tokens have been consumed past the last boundary, so the response cannot
    /// be resumed: the batch is closed and the statement state cleared, or the
    /// next command would be refused as already executing. The connection is
    /// retired unless the failure was an interruption whose ATTENTION settled
    /// cleanly. The failure deliberately wins over the SQL errors collected so
    /// far: it is what decides whether the connection can be reused.
    pub(super) fn abandon_failed_statement(
        &mut self,
        error: crate::error::Error,
    ) -> crate::error::Error {
        self.execution_context.set_has_open_batch(false);
        self.current_metadata = None;
        self.current_result_set_has_been_read_till_end = true;
        let dropped = self.row_set_errors.len();
        if dropped > 0 {
            warn!(
                count = dropped,
                error = ?error,
                "Discarding statement errors collected before the read failed"
            );
        }
        // The walk is over: back to `Abort`, so the rule that brought us here
        // does not fire again for the same failure.
        self.reset_statement_walk_state();
        self.retire_after_failed_drain(&error);
        error
    }

    /// Whether a read failed inside a token whose end cannot be found, leaving
    /// the reader at an unknown offset; see [`fail_read`](Self::fail_read).
    pub(super) fn leaves_a_token_unread(error: &crate::error::Error) -> bool {
        is_classification_error(error) || is_unreadable_token_error(error)
    }

    /// Settles a read that failed while consuming the response and returns the
    /// error to report, closing a [`BatchErrorMode::Continue`] walk the failure
    /// leaves unreadable (see [`end_walk_on_read_error`](Self::end_walk_on_read_error)).
    ///
    /// A token the client could not read past ends the walk in either mode:
    /// an unknown token type, a known one without a parser, or a rejected
    /// DATACLASSIFICATION. None has a length prefix to skip by, so its unread
    /// bytes can pass for other tokens, a final DONE among them, and a later
    /// drain would report success over a desynchronized stream. msodbcsql and
    /// SqlClient break the connection here too.
    pub(super) fn fail_read(&mut self, error: crate::error::Error) -> crate::error::Error {
        self.settle_interrupted_read(&error);
        if Self::leaves_a_token_unread(&error) {
            return self.abandon_failed_statement(error);
        }
        self.end_walk_on_read_error(error)
    }

    /// Under [`BatchErrorMode::Continue`], `has_open_batch()` after an `Err`
    /// means the response can still be walked. A statement error keeps it open:
    /// the walk goes on past it. Any other error met while consuming the response
    /// — a transport or decode failure, an unexpected or malformed token —
    /// leaves the reader at an unknown point, so it closes the batch and retires
    /// the connection (unless a timeout or cancellation settled cleanly, which
    /// has already reset the walk). That includes the window before the first
    /// result boundary, when the batch is not yet marked open but its response is
    /// already being read. Every place that consumes the response routes its
    /// errors through here; an error raised before anything is read leaves the
    /// stream intact and does not.
    pub(super) fn end_walk_on_read_error(
        &mut self,
        error: crate::error::Error,
    ) -> crate::error::Error {
        if self.batch_error_mode == BatchErrorMode::Continue
            && !matches!(error, crate::error::Error::SqlServerError { .. })
        {
            return self.abandon_failed_statement(error);
        }
        error
    }

    /// [`end_walk_on_read_error`](Self::end_walk_on_read_error) for the
    /// synchronous `try_*` row reads, applied where they return. A `UsageError`
    /// is exempt: those reads raise it only to reject a call, before reading.
    /// What their transport reads return passes through
    /// [`buffered_read_error`](Self::buffered_read_error) first, so a failure
    /// after bytes were consumed can never carry that variant.
    pub(super) fn end_walk_on_try_read_error<T>(&mut self, result: TdsResult<T>) -> TdsResult<T> {
        match result {
            Err(error) if !matches!(error, UsageError(_)) => {
                Err(self.end_walk_on_read_error(error))
            }
            other => other,
        }
    }

    /// Reports a failure of a synchronous `try_*` transport read as a
    /// [`ProtocolError`](crate::error::Error::ProtocolError) rather than a
    /// `UsageError`. Once the response is being read, a failure is about the
    /// response, not the call, so it must end a `Continue` walk; see
    /// [`end_walk_on_try_read_error`](Self::end_walk_on_try_read_error).
    pub(super) fn buffered_read_error(error: crate::error::Error) -> crate::error::Error {
        match error {
            UsageError(message) => crate::error::Error::ProtocolError(message),
            other => other,
        }
    }

    /// Only [`execute`](Self::execute) honours [`ExecuteOptions::on_error`]. The
    /// option is on the shared [`ExecuteOptions`], so a caller can pass
    /// `Continue` to any entry point that takes one — the RPC entry points,
    /// `unprepare`, transaction requests — and each uses
    /// [`BatchErrorMode::Abort`]; say so in a trace rather than drop it silently.
    pub(super) fn note_on_error_ignored(on_error: BatchErrorMode) {
        if on_error != BatchErrorMode::Abort {
            debug!(
                ?on_error,
                "Only execute honours ExecuteOptions::on_error; using Abort"
            );
        }
    }

    /// Clears what describes the statements of one request, at every request
    /// boundary: the error mode goes back to [`BatchErrorMode::Abort`] until an
    /// `execute` asks otherwise, and nothing from the previous request's
    /// statements carries over.
    pub(super) fn reset_statement_walk_state(&mut self) {
        self.batch_error_mode = BatchErrorMode::Abort;
        self.statement_error_completion_pending = false;
        self.failed_statement_done_pending = false;
        self.take_row_set_errors();
        self.last_result_row_count = None;
        self.current_data_classification = None;
    }

    /// Takes the errors collected inside a row set, resetting the token and
    /// text counts that bound their run with them. Every take or clear of the
    /// list goes through here, so the counts cannot disagree with it.
    pub(super) fn take_row_set_errors(&mut self) -> Vec<SqlErrorInfo> {
        self.row_set_error_tokens = 0;
        self.row_set_error_bytes = 0;
        std::mem::take(&mut self.row_set_errors)
    }

    /// Text an error holds, counted against
    /// [`MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT`].
    pub(super) fn error_text_bytes(error: &SqlErrorInfo) -> usize {
        error.message.len()
            + error.server_name.as_ref().map_or(0, String::len)
            + error.proc_name.as_ref().map_or(0, String::len)
    }

    pub(super) fn too_many_errors_for_one_statement() -> crate::error::Error {
        crate::error::Error::ProtocolError(
            "Too many ERROR tokens for one statement without a DONE".to_string(),
        )
    }

    pub(super) fn too_much_error_text_for_one_statement() -> crate::error::Error {
        crate::error::Error::ProtocolError(
            "Too much ERROR text for one statement without a DONE".to_string(),
        )
    }

    pub(super) fn too_many_tokens_after_statement_error() -> crate::error::Error {
        crate::error::Error::ProtocolError(
            "Too many tokens after a statement error without a DONE".to_string(),
        )
    }

    /// The row count the server reported in the DONE token that closed the row
    /// set just read, or `None` if it sent none.
    ///
    /// Read it once [`next_row`](ResultSet::next_row) has returned `None`, before
    /// [`advance()`](Self::advance) moves on. It fills the one gap in
    /// statement-wise navigation: a no-row statement's count already arrives on
    /// [`StatementResult::NoRows`], but a row set's count is only known after its
    /// rows. Together they give one count per statement without a separate log.
    ///
    /// `None` means the server reported no count — `SET NOCOUNT ON`, for one —
    /// which is deliberately distinct from `Some(0)`, an empty row set whose
    /// count was reported. It is also `None` while a row set is still being read,
    /// once [`advance()`](Self::advance) moves past it, after a no-row statement,
    /// after a cancellation, after [`close_query`](Self::close_query), and for
    /// prepared batches, which report counts through [`PreparedBatchResult`].
    pub fn last_result_row_count(&self) -> Option<u64> {
        self.last_result_row_count
    }

    /// Returns the procedure's `RETURN` value from the most recent RPC, or
    /// `None` when the server sent no `ReturnStatus` (0x79) token.
    ///
    /// Like [`get_return_values()`](Self::get_return_values) this is only
    /// populated once the token stream has been read, so call it after the
    /// result sets are consumed. ODBC surfaces it as the `{? = call ...}`
    /// return-status parameter.
    pub fn get_return_status(&self) -> Option<i32> {
        match self.last_return_status {
            ReturnStatus::Received(value) => Some(value),
            ReturnStatus::NotReceived => None,
        }
    }

    /// Returns the informational (INFO-token) messages captured from the
    /// current or most recent command's token stream — server `PRINT` output
    /// and low-severity `RAISERROR`/context notices.
    ///
    /// The buffer is reset at the start of each command, so this reflects only
    /// the most recent one. Messages are **retained even when that command
    /// returned an error**: a failed statement/RPC/batch surfaces its errors in
    /// [`Error::SqlServerError`](crate::error::Error::SqlServerError) whose
    /// `diagnostics.info_messages` is empty on the statement path, so any INFO it
    /// emitted must still be read from here. ([`close_query()`](Self::close_query)
    /// deliberately preserves the buffer for the same reason.)
    pub fn info_messages(&self) -> &[SqlInfoMessage] {
        &self.info_messages
    }

    /// Drains and returns the captured informational messages, leaving the
    /// buffer empty.
    ///
    /// Same lifecycle as [`info_messages()`](Self::info_messages): the buffer
    /// reflects the current/most-recent command, is populated even when that
    /// command errored (statement-path errors carry no INFO in
    /// [`Error::SqlServerError`](crate::error::Error::SqlServerError)), and is
    /// reset at the next command's start — so drain it before issuing the next
    /// command if you need the messages.
    pub fn take_info_messages(&mut self) -> Vec<SqlInfoMessage> {
        std::mem::take(&mut self.info_messages)
    }

    /// Appends messages retained across internal commands that make up one
    /// caller-visible operation. Drain earlier messages before starting a command.
    pub fn extend_info_messages(&mut self, messages: Vec<SqlInfoMessage>) {
        self.info_messages.extend(messages);
    }

    /// Replaces the previous command's messages with the ones a transaction
    /// request run on another session collected, as a command start would.
    pub(super) fn replace_info_messages(&mut self, messages: Vec<SqlInfoMessage>) {
        self.info_messages = messages;
        self.next_diagnostic_ordinal = 0;
    }

    /// Records that a streamed chunk was written with a substituted character.
    ///
    /// The materialized path detects this during serialization and carries it on
    /// the message; a data-at-execution chunk is converted by the caller and
    /// written straight to the wire, so the caller reports it here instead. Both
    /// land on the same flag, drained once by
    /// [`take_code_page_conversion_loss`](Self::take_code_page_conversion_loss)
    /// when the statement completes — a diagnostic posted on the `SQLPutData`
    /// that produced it would be cleared by the next ODBC call on the handle.
    pub fn note_code_page_conversion_loss(&mut self) {
        self.code_page_conversion_loss = true;
    }

    /// Replaces the substitution verdict outright.
    ///
    /// In-crate only, and deliberately so: it lets the caller assert a verdict
    /// for a message it did not serialize, which is safe exactly once — inside
    /// [`BulkCopy::write_to_server_zerocopy`](crate::connection::bulk_copy::BulkCopy::write_to_server_zerocopy),
    /// which drains the flag after each batch so one batch's verdict cannot
    /// overwrite another's, then restores the accumulated result here. Mirrors
    /// how it restores [`extend_info_messages`](Self::extend_info_messages) over
    /// the same span. External callers get
    /// [`note_code_page_conversion_loss`](Self::note_code_page_conversion_loss),
    /// which can only ever set the flag.
    pub(crate) fn set_code_page_conversion_loss(&mut self, had_loss: bool) {
        self.code_page_conversion_loss = had_loss;
    }

    /// Drains the "a character was substituted on the way to the wire" flag for
    /// the work most recently completed on this connection.
    ///
    /// Set when a narrow (VARCHAR/CHAR/TEXT) value carried a character the
    /// encoding it was sent in could not represent: the serializers write `?`
    /// for it, matching msodbcsql and SQL Server's own `CAST`, rather than the
    /// numeric character reference `encoding_rs` would emit (AB#47598). That
    /// encoding comes from the collation the value carries, so this reports the
    /// conversion *this driver* performed, not any later one the server does.
    /// The substitution is not an error — `mssql-odbc` reports it as SQLSTATE
    /// `01000` only when the application asked for it via
    /// `SQL_COPT_SS_WARN_ON_CP_ERROR`.
    ///
    /// Normally reflects one message and is replaced by the next send, so read
    /// it before issuing another command. A bulk copy is the exception: it
    /// spans several messages and reports the aggregate across every batch, so
    /// one read after `write_to_server_zerocopy` covers the whole operation.
    ///
    /// Always Encrypted parameters report substitution performed while fitting
    /// plaintext to the destination collation before encryption. Encrypted
    /// result values and bulk-copy cells remain silent because their encryption
    /// paths do not perform narrow conversion. See
    /// [`StreamingBulkLoadWriter::code_page_conversion_loss`](crate::message::bulk_load::StreamingBulkLoadWriter::code_page_conversion_loss).
    pub fn take_code_page_conversion_loss(&mut self) -> bool {
        std::mem::take(&mut self.code_page_conversion_loss)
    }

    pub(super) fn capture_info_message(&mut self, token: &crate::token::tokens::InfoToken) {
        let mut message = SqlInfoMessage::from(token);
        message.diagnostic_ordinal = self.next_diagnostic_ordinal;
        self.next_diagnostic_ordinal = self.next_diagnostic_ordinal.saturating_add(1);
        if let Some(batch) = self.prepared_batch.as_mut()
            && let Some(row) = batch.current.as_mut()
        {
            message.parameter_set = Some(row.row_index);
            row.has_info = true;
        }
        self.info_messages.push(message);
    }

    /// Drops the previous request's output values together with the output
    /// names it sent unnamed, so a later RPC's RETURNVALUEs (for example a
    /// cursor RPC's) are never renamed with them.
    pub(in crate::connection) fn clear_return_values(&mut self) {
        self.return_values.clear();
        self.output_names_by_ordinal.clear();
    }

    /// Resets the informational-message buffer at the start of a new command so
    /// [`info_messages()`](Self::info_messages) reflects only that command.
    ///
    /// Call this at the top of every public token-consuming command, before
    /// consuming the response (and before `check_and_reconnect` where
    /// applicable): a transparent reconnect repopulates login messages for the
    /// new session *after* this point, so those remain visible as part of the
    /// command that triggered the reconnect.
    pub(super) fn begin_command(&mut self) {
        self.prepared_batch = None;
        self.settle_abandoned_reset_verification();
        self.interrupted_read_settled = false;
        self.info_messages.clear();
        self.next_diagnostic_ordinal = 0;
        // A token parked by the look-ahead belongs to the previous response;
        // replaying it here would desynchronize this command's reader.
        self.parked_token = None;
        // Clear output parameters / return values from the previous command so a
        // fully-navigated prior RPC does not leave `get_return_values()` /
        // `retrieve_output_params()` reporting stale values for this new command.
        self.clear_return_values();
        // Every execution RPC path (plain batch, sp_executesql, sp_execute,
        // sp_prepexec, stored proc) funnels through here, so reset the
        // affected-row count for the new command. A prior DML count must not
        // leak into `SQLRowCount` when this command reports none (DDL /
        // `SET NOCOUNT ON` / SELECT).
        self.last_rows_affected = -1;
        self.dml_result_counts.clear();
        self.reset_statement_walk_state();
    }

    /// The live server handle the client holds for `statement_id`, if any.
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn prepared_handle_for_test(&self, statement_id: StatementId) -> Option<i32> {
        self.prepared_handle_get(statement_id)
    }

    pub(super) fn abort_pending_prepare_capture(&mut self) {
        self.pending_capture = None;
        self.pending_prepared_param_encryption = None;
    }

    /// Retrieves a snapshot of the output parameters (including return values)
    /// that have been retrieved from the result stream.
    ///
    /// Returns `None` if there are no output parameters, otherwise returns
    /// a reference to the collected return values.
    pub fn retrieve_output_params(&self) -> TdsResult<Option<&Vec<ReturnValue>>> {
        if self.return_values.is_empty() {
            Ok(None)
        } else {
            Ok(Some(&self.return_values))
        }
    }
}
