// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

impl TdsClient {
    /// Takes completion records accumulated while fetching or advancing a
    /// row-preserving prepared batch. `complete` is final only once the batch
    /// is closed; an open batch may still have parameter sets in flight.
    pub fn take_prepared_batch_results(&mut self) -> Option<PreparedBatchResult> {
        let batch = self.prepared_batch.as_mut()?;
        Some(PreparedBatchResult {
            rows: std::mem::take(&mut batch.completed),
            complete: batch.current.is_none() && batch.remaining.len() == 0,
        })
    }

    /// Index of the parameter set currently producing results, if any.
    pub fn current_parameter_set(&self) -> Option<usize> {
        self.prepared_batch
            .as_ref()?
            .current
            .as_ref()
            .map(|row| row.row_index)
    }

    /// The set the last [`advance`](Self::advance) navigated away from when all
    /// of its pending errors were read while discarding its unread rows.
    /// msodbcsql's `SQLMoreResults` posts those without failing the call, but
    /// fails on an error read after the discarded result ends. Call before
    /// [`take_prepared_batch_results`](Self::take_prepared_batch_results).
    pub fn quietly_discarded_parameter_set(&self) -> Option<usize> {
        let batch = self.prepared_batch.as_ref()?;
        let (set, errors) = batch.discarded?;
        batch
            .current
            .iter()
            .chain(batch.completed.iter())
            .any(|row| row.row_index == set && !row.errors.is_empty() && row.errors.len() == errors)
            .then_some(set)
    }

    /// Whether the current response is a row-preserving prepared batch whose
    /// completion records [`take_prepared_batch_results`](Self::take_prepared_batch_results)
    /// can report.
    pub fn has_prepared_batch(&self) -> bool {
        self.prepared_batch.is_some()
    }

    /// Returns whether statement errors leave the current language batch open
    /// so the caller can continue with the next statement.
    pub fn continues_batch_on_error(&self) -> bool {
        self.batch_error_mode == BatchErrorMode::Continue
    }

    pub(super) fn observe_prepared_batch_done(&mut self, token: &Tokens) -> TdsResult<()> {
        let Some(batch) = self.prepared_batch.as_mut() else {
            return Ok(());
        };
        let (done, in_proc) = match token {
            Tokens::DoneInProc(done) => (done, true),
            Tokens::Done(done) | Tokens::DoneProc(done) => (done, false),
            _ => return Ok(()),
        };
        let row = batch.current.as_mut().ok_or_else(|| {
            crate::error::Error::ProtocolError("Unexpected prepared batch completion".to_string())
        })?;
        if done.has_error() && row.errors.is_empty() {
            return Err(self.abandon_unexplained_batch_error(!in_proc && done.ends_response()));
        }
        if done.status.contains(DoneStatus::COUNT) && done.cur_cmd != CurrentCommand::Select {
            row.rows_affected = Some(
                row.rows_affected
                    .unwrap_or(0)
                    .saturating_add(done.row_count),
            );
        }
        if in_proc {
            return Ok(());
        }
        if let Some(row) = batch.current.take() {
            batch.completed.push(row);
        }
        if done.status.contains(DoneStatus::RPC_IN_BATCH) {
            batch.current = batch.remaining.next().map(PreparedBatchReadState::next_row);
            if batch.current.is_none() {
                return Err(self.reject_prepared_batch(
                    "Batched RPC continuation does not match the submitted parameter sets",
                ));
            }
        } else if done.has_more() {
            return Err(
                self.reject_prepared_batch("Batched RPC results ended without a final DONE")
            );
        }
        Ok(())
    }

    pub(super) async fn advance_prepared_batch(&mut self) -> TdsResult<StatementResult> {
        let result = self.read_prepared_batch_result().await;
        if let Err(error) = &result {
            self.abandon_prepared_batch(error);
        }
        result
    }

    /// Ends a prepared batch whose read failed. Shares the RPC terminator's
    /// failure rule: an interruption whose ATTENTION went unacknowledged
    /// disables session recovery so the retired connection is not reopened, an
    /// acknowledged one keeps the connection, and any other error retires it.
    pub(super) fn abandon_prepared_batch(&mut self, error: &crate::error::Error) {
        self.current_metadata = None;
        self.current_result_set_has_been_read_till_end = true;
        self.prepared_batch = None;
        self.fail_rpc_terminator_look_ahead(error);
    }

    /// Reads a batched RPC's trailer after its row set, stopping at that RPC's
    /// DONE so the next parameter set's results stay unread. msodbcsql's
    /// `OnDone` records the set's status at the same token. Anything other than
    /// one RETURNSTATUS and that DONE is parked for the next advance.
    pub(super) async fn settle_prepared_batch_terminator(
        &mut self,
        parser_context: &ParserContext,
    ) -> TdsResult<()> {
        self.current_result_ended_with_done_in_proc = false;
        let result = async {
            let mut token = self.next_response_token(parser_context).await?;
            if let Tokens::ReturnStatus(return_status) = &token {
                self.last_return_status = ReturnStatus::Received(return_status.value);
                token = self.next_response_token(parser_context).await?;
            }
            match token {
                Tokens::Done(_) | Tokens::DoneProc(_) => {
                    if self
                        .prepared_batch
                        .as_ref()
                        .is_some_and(|batch| batch.current.is_none())
                    {
                        self.apply_result_boundary(ResultBoundaryKind::End);
                    }
                }
                other => self.parked_token = Some(Box::new(other)),
            }
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            self.abandon_prepared_batch(error);
        }
        result
    }

    pub(super) async fn read_prepared_batch_result(&mut self) -> TdsResult<StatementResult> {
        let leaving = self.current_parameter_set();
        if self.maybe_has_unread_rows() {
            self.drain_rows().await?;
        }
        if let Some(batch) = self.prepared_batch.as_mut() {
            batch.discarded = leaving.map(|set| {
                let errors = batch
                    .current
                    .iter()
                    .chain(batch.completed.iter())
                    .find(|row| row.row_index == set)
                    .map_or(0, |row| row.errors.len());
                (set, errors)
            });
        }
        let parser_context = ParserContext::ColumnEncryption(
            self.negotiated_settings.is_column_encryption_supported(),
        );
        while self
            .prepared_batch
            .as_ref()
            .is_some_and(|batch| batch.current.is_some())
        {
            let token = self.next_response_token(&parser_context).await?;
            match token {
                Tokens::ColMetadata(metadata) => {
                    self.read_result_set_classification(&metadata).await?;
                    if let Some(batch) = self.prepared_batch.as_mut()
                        && let Some(row) = batch.current.as_mut()
                    {
                        row.has_result_set = true;
                    }
                    self.last_rows_affected = -1;
                    return Ok(self.apply_result_boundary(ResultBoundaryKind::RowSet(metadata)));
                }
                Tokens::Done(_) | Tokens::DoneProc(_) | Tokens::DoneInProc(_) => {}
                Tokens::Error(error) => {
                    self.record_error_token(&error);
                }
                other => self.apply_drain_side_effect(other, &mut Vec::new())?,
            }
        }
        Ok(self.apply_result_boundary(ResultBoundaryKind::End))
    }

    /// Fails a parameter set whose DONE-family token carries an error flag
    /// (`has_error()`: DONE_ERROR or DONE_SRVERROR, MS-TDS 2.2.7.6) with no ERROR
    /// token filed under it. `terminal` is whether that token ended the
    /// response.
    fn reject_unexplained_batch_error(
        &mut self,
        done: &DoneToken,
        terminal: bool,
        errors: &[SqlErrorInfo],
    ) -> TdsResult<()> {
        if done.has_error() && errors.is_empty() {
            return Err(self.abandon_unexplained_batch_error(terminal));
        }
        Ok(())
    }

    /// Drops the stream, not just the dead flag: `get_dtc_address` sends
    /// without consulting it. A DONE that ended the response leaves the wire in
    /// sync, so session recovery stays as it was; any other leaves tokens
    /// unread, a desync, so recovery is disarmed with the rest of
    /// `reject_prepared_batch`.
    fn abandon_unexplained_batch_error(&mut self, terminal: bool) -> crate::error::Error {
        const MESSAGE: &str = "Server reported an error for a batched RPC without an ERROR token";
        if terminal {
            self.transport.abort_transport();
            return crate::error::Error::ProtocolError(MESSAGE.to_string());
        }
        self.reject_prepared_batch(MESSAGE)
    }

    /// Fails a batch whose response disagrees with what was sent. The rest of
    /// the response is unread, so the stream is dropped; the mismatch is a
    /// desync, not a lost transport, so session recovery is disarmed too
    /// (`retire_after_failed_drain`) - a later close that meets the dropped
    /// stream would otherwise read as transport loss and leave it armed.
    fn reject_prepared_batch(&mut self, message: &str) -> crate::error::Error {
        let error = crate::error::Error::ProtocolError(message.to_string());
        self.retire_after_failed_drain(&error);
        error
    }

    /// A read or side effect that fails mid-drain leaves the rest of the
    /// response unread, and the caller closes the batch on any error, so no
    /// later drain consumes it: drop the stream as `drain_stream_or_retire`
    /// does. The DONE rejections retire through their own sites instead,
    /// because a terminal one keeps session recovery as it was. The failure,
    /// not a collected server ERROR, is what the caller sees: those ERRORs
    /// belong to parameter-set results, completed or not, that are never
    /// returned (see `warn_discarded_batch_errors`).
    fn retire_failed_batch_drain(
        &mut self,
        error: crate::error::Error,
        completed: &[PreparedBatchRowResult],
        current_errors: usize,
    ) -> crate::error::Error {
        let error = Self::warn_discarded_batch_errors(error, completed, current_errors);
        self.retire_after_failed_read(&error);
        error
    }

    /// Every drain exit that fails the batch discards the per-set results, so
    /// it logs how many server ERRORs went with them: those filed under
    /// completed sets and the failing set's own. Retirement is left to the
    /// exit, whose recovery policy differs.
    fn warn_discarded_batch_errors(
        error: crate::error::Error,
        completed: &[PreparedBatchRowResult],
        current_errors: usize,
    ) -> crate::error::Error {
        let discarded_errors =
            completed.iter().map(|set| set.errors.len()).sum::<usize>() + current_errors;
        if discarded_errors > 0 {
            warn!(
                count = discarded_errors,
                error = ?error,
                "Discarding batched RPC errors collected before the drain failed"
            );
        }
        error
    }

    pub(super) async fn drain_prepared_batch(
        &mut self,
        row_indices: Vec<usize>,
    ) -> TdsResult<PreparedBatchResult> {
        let expected_rows = row_indices.len();
        let parser_context = ParserContext::ColumnEncryption(
            self.negotiated_settings.is_column_encryption_supported(),
        );
        let mut results = Vec::with_capacity(row_indices.len());
        let mut row_indices = row_indices.into_iter();
        let mut current_index = row_indices.next().ok_or_else(|| {
            UsageError("Prepared RPC batch contains no executable rows".to_string())
        })?;
        let mut errors = Vec::new();
        let mut rows_affected = None;
        let mut has_result_set = false;
        let mut info_count = self.info_messages.len();

        let mut row_set_done = None;
        loop {
            let token = match row_set_done.take() {
                Some(done) => done,
                None => self
                    .next_response_token(&parser_context)
                    .await
                    .map_err(|error| {
                        self.retire_failed_batch_drain(error, &results, errors.len())
                    })?,
            };
            match token {
                Tokens::ColMetadata(metadata) => {
                    has_result_set = true;
                    // The DONE ending the row set is accounted for like any
                    // other when it can end the RPC: a DONEINPROC ends only the
                    // statement, and DONE_RPCINBATCH, not MORE, says another
                    // set follows. A DONE or DONEPROC with MORE alone stays a
                    // statement boundary inside the RPC.
                    let done = self
                        .drain_result_set_rows(metadata, &mut errors)
                        .await
                        .map_err(|error| {
                            self.retire_failed_batch_drain(error, &results, errors.len())
                        })?;
                    if let Tokens::Done(statement) | Tokens::DoneProc(statement) = &done
                        && statement.has_more()
                        && !statement.status.contains(DoneStatus::RPC_IN_BATCH)
                    {
                        self.reject_unexplained_batch_error(statement, false, &errors)
                            .map_err(|error| {
                                Self::warn_discarded_batch_errors(error, &results, 0)
                            })?;
                        continue;
                    }
                    row_set_done = Some(done);
                }
                Tokens::DoneInProc(done) => {
                    self.reject_unexplained_batch_error(&done, false, &errors)
                        .map_err(|error| Self::warn_discarded_batch_errors(error, &results, 0))?;
                    if done.status.contains(DoneStatus::COUNT)
                        && done.cur_cmd != CurrentCommand::Select
                    {
                        rows_affected =
                            Some(rows_affected.unwrap_or(0u64).saturating_add(done.row_count));
                    }
                }
                Tokens::DoneProc(done) | Tokens::Done(done) => {
                    if done.status.contains(DoneStatus::COUNT)
                        && done.cur_cmd != CurrentCommand::Select
                    {
                        rows_affected =
                            Some(rows_affected.unwrap_or(0u64).saturating_add(done.row_count));
                    }
                    self.reject_unexplained_batch_error(&done, done.ends_response(), &errors)
                        .map_err(|error| Self::warn_discarded_batch_errors(error, &results, 0))?;

                    // msodbcsql treats any non-DONEINPROC DONE as the parameter
                    // set boundary (sqlctokn.cpp:2329) and uses DONE_RPCINBATCH
                    // only to say another command follows (:2413). So every DONE
                    // reaching here reports its set; the flag decides whether to
                    // expect another, never whether this one counts.
                    self.file_under_parameter_set(&mut errors, info_count, current_index);
                    results.push(PreparedBatchRowResult {
                        row_index: current_index,
                        rows_affected,
                        errors,
                        has_result_set,
                        has_info: self.info_messages.len() != info_count,
                    });

                    if !done.status.contains(DoneStatus::RPC_IN_BATCH) {
                        if done.has_more() {
                            // No further RPC, yet the server says more tokens
                            // follow: the batch never reached a final DONE, so
                            // this connection cannot go back to the pool.
                            let error = self.reject_prepared_batch(
                                "Batched RPC results ended without a final DONE",
                            );
                            return Err(Self::warn_discarded_batch_errors(error, &results, 0));
                        }
                        break;
                    }
                    match row_indices.next() {
                        Some(next_index) => current_index = next_index,
                        None => {
                            let error = self.reject_prepared_batch(
                                "Server returned more batched RPC results than were sent",
                            );
                            return Err(Self::warn_discarded_batch_errors(error, &results, 0));
                        }
                    }
                    errors = Vec::new();
                    rows_affected = None;
                    has_result_set = false;
                    info_count = self.info_messages.len();
                }
                Tokens::Error(error_token) => {
                    errors.push(self.record_error_token(&error_token));
                }
                other => self
                    .apply_drain_side_effect(other, &mut errors)
                    .map_err(|error| {
                        self.retire_failed_batch_drain(error, &results, errors.len())
                    })?,
            }
        }

        // A short batch means the stream ended at a final DONE before every
        // command reported - an accounting mismatch, not a desynchronised
        // socket, so the connection stays usable and `complete` carries it.
        let complete = results.len() == expected_rows;

        self.execution_context.set_has_open_batch(false);
        self.current_result_set_has_been_read_till_end = true;
        self.current_metadata = None;

        let result = PreparedBatchResult {
            rows: results,
            complete,
        };
        self.last_rows_affected = result.total_rows_affected().unwrap_or(-1);
        Ok(result)
    }

    /// Stamps the diagnostics a drained batch read for one parameter set with
    /// that set, as the row-preserving reader does when each token arrives:
    /// `errors`, and the messages captured from `first_message_index` on.
    pub(super) fn file_under_parameter_set(
        &mut self,
        errors: &mut [SqlErrorInfo],
        first_message_index: usize,
        parameter_set: usize,
    ) {
        for error in errors {
            error.parameter_set = Some(parameter_set);
        }
        for message in self.info_messages.iter_mut().skip(first_message_index) {
            message.parameter_set = Some(parameter_set);
        }
    }
}
