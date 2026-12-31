// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

/// What [`TdsClient::drain_stream_flagging_done_errors`] read.
pub(super) struct DrainedStream {
    pub(super) errors: Vec<SqlErrorInfo>,
    pub(super) saw_error_done: bool,
    /// True if any token outside `[INFO*] DONE(DONE_ERROR, !MORE, !ATTN, !SRVERROR)`
    /// was observed while draining (e.g. `ENVCHANGE`, `SESSIONSTATE`, `COLMETADATA`,
    /// `DONEPROC`, `DONEINPROC`, `DONE_ATTN`, `RETURNVALUE`, `RETURNSTATUS`).
    pub(super) saw_unexpected_for_withdrawal: bool,
}

impl TdsClient {
    /// Collects a return value. While an `sp_prepexec` is in flight (an armed
    /// `pending_capture`) the `@handle` (RETURNVALUE ordinal 0) is diverted into
    /// the client's prepared handle map instead of being surfaced; every
    /// `Tokens::ReturnValue` funnels through here so capture works regardless of
    /// which drain path reads the stream. For every other RPC `pending_capture`
    /// is `None` and ordinal 0 is a genuine output parameter, so it falls
    /// through to `return_values`.
    pub(super) fn push_return_value(&mut self, return_value: ReturnValue) {
        if let Some(statement_id) = self.pending_capture
            && return_value.param_ordinal == 0
            && let ColumnValues::Int(handle) = &return_value.value
        {
            // Route the handle into the client's map under the
            // statement's id and divert it from `return_values`. `execute_prepared`
            // arms `pending_capture` only when the id was absent from the map, so
            // this never overwrites a live handle.
            self.pending_capture = None;
            let previous = self.prepared_handles.insert(statement_id, *handle);
            debug_assert!(
                previous.is_none(),
                "prepared handle map overwrote a live entry for a reused StatementId"
            );
            if let Some(describe) = self.pending_prepared_param_encryption.take() {
                self.prepared_param_encryption
                    .insert(statement_id, describe);
            }
            return;
        }
        self.return_values.push(return_value);
    }

    #[instrument(skip(self), level = "info")]
    pub(super) async fn drain_rows(&mut self) -> TdsResult<()> {
        if self.maybe_has_unread_rows() {
            // A pull cursor may be partway through a row or PLP value; finish
            // discarding it before reading the next ROW/NBCROW token.
            self.drain_active_row_if_needed().await?;
            if self.current_result_set_has_been_read_till_end {
                return Ok(());
            }
            let Some(metadata) = self.current_metadata.as_ref().map(Arc::clone) else {
                self.abort_pending_prepare_capture();
                return Err(self.end_walk_on_read_error(UsageError(
                    "No metadata found while draining the current result set".to_string(),
                )));
            };
            // Discard ciphertext without resolving keys or decoding values.
            // Key-store I/O must not delay reaching cancellation settlement.
            let context = ParserContext::ColumnMetadata(metadata, None);
            loop {
                let start = Instant::now();
                let result = self
                    .transport
                    .receive_row_into(
                        &context,
                        self.remaining_request_timeout,
                        self.cancel_handle.as_ref(),
                        ColumnPolicy::SkipAll,
                        &mut DiscardRowWriter,
                    )
                    .await;
                self.update_remaining_timeout(start);
                match result {
                    Ok(RowReadResult::RowWritten) => {}
                    Ok(RowReadResult::RowPaused(_) | RowReadResult::PlpPaused(_)) => {
                        self.abort_pending_prepare_capture();
                        return Err(self.end_walk_on_read_error(
                            crate::error::Error::ProtocolError(
                                "Unexpected pause while discarding a full row".to_string(),
                            ),
                        ));
                    }
                    Ok(RowReadResult::Token(token)) => {
                        match Box::pin(self.handle_row_read_token(token)).await {
                            Ok(Some(false)) => break,
                            Ok(_) => {}
                            Err(error) => {
                                self.abort_pending_prepare_capture();
                                return Err(self.end_walk_on_read_error(error));
                            }
                        }
                    }
                    Err(error) => {
                        let error = self.fail_read(error);
                        self.abort_pending_prepare_capture();
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    /// True when a drain failed because the transport went away, rather than
    /// because the token stream lost sync.
    ///
    /// The distinction decides the remedy, so the two must not be collapsed. A
    /// desynchronized stream is unrecoverable: the reader is parked at an
    /// unknown offset in a response that is otherwise fine, and nothing can
    /// resynchronize it. A socket that dropped mid-drain has no offset left to
    /// recover — there is nothing to read from — and that is exactly the case
    /// connection resiliency was built to handle transparently.
    pub(super) fn drain_failure_lost_the_transport(error: &crate::error::Error) -> bool {
        matches!(
            error,
            crate::error::Error::Io(_)
                | crate::error::Error::ConnectionClosed(_)
                | crate::error::Error::ConnectionError(_)
                | crate::error::Error::TlsError(_)
                | crate::error::Error::TlsHandshakeError { .. }
        )
    }

    /// Retires the connection after a drain failed, picking the remedy that
    /// fits the cause.
    ///
    /// A timeout or cancellation returned after a successful ATTENTION is not a
    /// failed drain: the one-shot settlement marker proves DONE_ATTN was reached,
    /// so that interruption leaves the connection live.
    ///
    /// Both cases mark the transport dead, which is what a pool consults, so a
    /// pooled consumer discards the connection either way. They differ in
    /// whether session recovery stays armed:
    ///
    /// * **Stream desync** (protocol error, or an interruption with no successful
    ///   settlement) — recovery is disarmed. The socket may be perfectly healthy,
    ///   so leaving it armed would let the next command silently reconnect and
    ///   paper over a decoder bug instead of surfacing it.
    /// * **Transport loss** (I/O, TLS, connection closed) — recovery is left
    ///   armed. Disarming it would turn a network blip that resiliency handles
    ///   transparently into a hard failure, and these run on routine cursor
    ///   open/close/fetch paths, not just exceptional ones.
    ///
    /// See [`Self::drain_failure_lost_the_transport`] for the split.
    ///
    /// What this does not do: it does not close the socket. A caller reusing
    /// this `TdsClient` directly is still stopped by the known-dead gate in
    /// [`Self::check_and_reconnect`]: after a desync it returns
    /// `ConnectionClosed`, and after a transport loss it attempts session
    /// recovery when it is available. Closing the socket here is the wrong remedy:
    /// `close_transport` writes a TLS close_notify on a socket we just failed to
    /// read from. This drain path only marks the session dead;
    /// interrupted writes additionally discard their transport without I/O.
    pub(super) fn retire_after_failed_drain(&mut self, error: &crate::error::Error) {
        if self.take_settled_drain_interruption(error) {
            return;
        }
        self.transport.mark_known_dead();
        if !Self::drain_failure_lost_the_transport(error) {
            self.recovery_context.session_recovery_negotiated = false;
        }
    }

    /// Consumes the settlement evidence produced by the failing drain itself.
    ///
    /// A successful ATTENTION still returns the original timeout or cancellation,
    /// but DONE_ATTN proves the stream is synchronized and must not be retired.
    pub(super) fn take_settled_drain_interruption(&mut self, error: &crate::error::Error) -> bool {
        let settled = std::mem::take(&mut self.interrupted_read_settled);
        settled
            && matches!(
                error,
                crate::error::Error::TimeoutError(_)
                    | crate::error::Error::OperationCancelledError(_)
            )
            && !self.transport.connection_known_dead()
    }

    /// Drains the stream, retiring the connection if the drain gives up partway.
    ///
    /// Call sites that would otherwise propagate a drain failure with a bare `?`
    /// use this instead, so the rule "a drain either reaches the terminal DONE
    /// or the connection is retired where it gave up" lives in one place rather
    /// than being re-derived at each site. A site added later that forgets the
    /// rule is then a missing call here, not a silent hole.
    ///
    /// The open-batch flag is cleared on failure for the same reason
    /// [`Self::close_query`] clears it: leaving it set masks the real error
    /// behind `ALREADY_EXECUTING_ERROR` on every later call, which is what made
    /// the original failure look like a permanent wedge.
    pub(in crate::connection) async fn drain_stream_or_retire(
        &mut self,
    ) -> TdsResult<Vec<SqlErrorInfo>> {
        match self.drain_stream_flagging_done_errors().await {
            // Callers decide success from the collected ERROR tokens alone, so an
            // error-flagged DONE (DONE_ERROR, or DONE_SRVERROR in its place for a
            // severe error, MS-TDS 2.2.7.6) with none would read as success.
            Ok(drained) if drained.saw_error_done && drained.errors.is_empty() => {
                self.execution_context.set_has_open_batch(false);
                self.current_result_set_has_been_read_till_end = true;
                Err(crate::error::Error::ProtocolError(
                    "Server reported error in DONE token without preceding ERROR token".to_string(),
                ))
            }
            Ok(drained) => Ok(drained.errors),
            Err(error) => {
                self.execution_context.set_has_open_batch(false);
                self.retire_after_failed_drain(&error);
                Err(error)
            }
        }
    }

    /// Drains all remaining tokens from the stream until a terminal DONE token.
    /// Collects any ERROR tokens encountered and returns them.
    ///
    /// A statement-scoped error (for example lock timeout 1222) does not abort
    /// the batch, so the server keeps streaming any result sets that follow it.
    /// A trailing row-returning result set must therefore be consumed through
    /// the row-decoding path: ROW/NBCROW tokens carry no length prefix and can
    /// only be parsed with the preceding COLMETADATA in the parser context.
    /// Skipping that step would leave unparsed row bytes in the transport and
    /// corrupt the connection for reuse.
    ///
    /// Callers that run after the request's error was already surfaced use this
    /// form: that error's DONE still carries the error flag, which the
    /// collected-errors list no longer explains.
    pub(in crate::connection) async fn drain_stream(&mut self) -> TdsResult<Vec<SqlErrorInfo>> {
        Ok(self.drain_stream_flagging_done_errors().await?.errors)
    }

    /// [`Self::drain_stream`], also reporting whether any drained DONE-family
    /// token carried an error flag ([`DoneToken::has_error`]). It returns only
    /// after the token that ends the response, so nothing is left unread.
    pub(super) async fn drain_stream_flagging_done_errors(&mut self) -> TdsResult<DrainedStream> {
        self.interrupted_read_settled = false;
        let mut collected_errors: Vec<SqlErrorInfo> = Vec::new();
        let mut saw_error_done = false;
        let mut saw_unexpected_for_withdrawal = false;
        // A COLMETADATA reached at the top level of the drain must be parsed with
        // the same Always Encrypted awareness as advance_to_result_boundary: when
        // column encryption is negotiated the token carries a CEK-table prefix
        // (empty or not) before the first column, and reading it with
        // ParserContext::None would misinterpret those bytes and desynchronize the
        // stream — the very corruption this drain exists to prevent.
        let parser_context = ParserContext::ColumnEncryption(
            self.negotiated_settings.is_column_encryption_supported(),
        );
        loop {
            let token = match self.next_response_token(&parser_context).await? {
                // A row-returning result set began. Consume its rows via the
                // row-decoding path and judge the DONE that ends it below.
                Tokens::ColMetadata(colmetadata) => {
                    saw_unexpected_for_withdrawal = true;
                    self.drain_result_set_rows(colmetadata, &mut collected_errors)
                        .await?
                }
                token => token,
            };

            match &token {
                Tokens::Done(done) => {
                    info!(?done);
                    saw_error_done |= done.has_error();
                    if !done.status.contains(DoneStatus::ERROR)
                        || done.status.intersects(
                            DoneStatus::MORE | DoneStatus::ATTN | DoneStatus::SERVER_ERROR,
                        )
                    {
                        saw_unexpected_for_withdrawal = true;
                    }
                }
                Tokens::DoneProc(done) | Tokens::DoneInProc(done) => {
                    info!(?done);
                    saw_error_done |= done.has_error();
                    saw_unexpected_for_withdrawal = true;
                }
                _ => {
                    if !matches!(token, Tokens::Info(_)) {
                        saw_unexpected_for_withdrawal = true;
                    }
                    self.apply_drain_side_effect(token, &mut collected_errors)?;
                    continue;
                }
            }
            if Self::ends_response(&token) {
                // Checked only here: sp_prepexec returns its `@handle` after a
                // failed statement's DONEINPROC, and that capture must land
                // before an unfulfilled one is aborted.
                if !collected_errors.is_empty() || saw_error_done {
                    self.abort_pending_prepare_capture();
                }
                break;
            }
        }
        Ok(DrainedStream {
            errors: collected_errors,
            saw_error_done,
            saw_unexpected_for_withdrawal,
        })
    }

    /// Whether `token` is a DONE or DONEPROC that ends the response; see
    /// [`done_ends_response`](Self::done_ends_response).
    pub(super) fn ends_response(token: &Tokens) -> bool {
        match token {
            Tokens::Done(done) | Tokens::DoneProc(done) => Self::done_ends_response(done, false),
            _ => false,
        }
    }

    /// Whether a DONE-family token ends the response. MORE clear alone does
    /// not: a DONEINPROC never does (MS-TDS 2.2.7.7), and DONE_RPCINBATCH on a
    /// DONEPROC means another RPC's tokens follow (2.2.7.8). Stopping at either
    /// leaves the rest unread on a connection that still reports healthy.
    pub(super) fn done_ends_response(done: &DoneToken, is_done_in_proc: bool) -> bool {
        !is_done_in_proc && done.ends_response()
    }

    /// Consumes every ROW/NBCROW token of one result set (given its
    /// `metadata`), discarding the decoded values, and returns the DONE,
    /// DONEPROC or DONEINPROC token that ends it, so the caller can judge
    /// whether it also ends the response or an RPC.
    ///
    /// Rows are read with [`ColumnPolicy::SkipAll`] into a [`DiscardRowWriter`],
    /// so `receive_row_into` fully consumes each row — including PLP payloads —
    /// without materializing any column and never yields a pause result here.
    pub(super) async fn drain_result_set_rows(
        &mut self,
        metadata: Arc<ColMetadataToken>,
        collected_errors: &mut Vec<SqlErrorInfo>,
    ) -> TdsResult<Tokens> {
        // Rows are skipped, so no cell decryptor is resolved: encrypted columns
        // are consumed as raw ciphertext bytes without decoding. Resolving a
        // decryptor here would add key-store round trips and decryption
        // failures — any of which returns `Err` and would mask the SQL error
        // that this drain exists to surface — and would overwrite
        // `self.current_decryptor` with a discarded set's metadata.
        let parser_context = ParserContext::ColumnMetadata(metadata, None);
        let mut discarded_rows: u64 = 0;
        loop {
            let start = Instant::now();
            let mut writer = DiscardRowWriter;
            let result = self
                .transport
                .receive_row_into(
                    &parser_context,
                    self.remaining_request_timeout,
                    self.cancel_handle.as_ref(),
                    ColumnPolicy::SkipAll,
                    &mut writer,
                )
                .await;
            self.update_remaining_timeout(start);
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    self.settle_interrupted_read(&error);
                    // See `fail_read`: the stream cannot be trusted after a
                    // token the client could not read past, and the
                    // prepared-batch drain does not retire on its own.
                    if Self::leaves_a_token_unread(&error) {
                        return Err(self.abandon_failed_statement(error));
                    }
                    return Err(error);
                }
            };

            match result {
                RowReadResult::RowWritten => {
                    discarded_rows += 1;
                }
                RowReadResult::RowPaused(_) | RowReadResult::PlpPaused(_) => {
                    return Err(crate::error::Error::ProtocolError(
                        "Row read paused while draining a result set; the drain writer never requests a pause".to_string(),
                    ));
                }
                RowReadResult::Token(token) => {
                    self.retire_on_server_error_done(&token);
                    match token {
                        Tokens::Done(_) | Tokens::DoneProc(_) | Tokens::DoneInProc(_) => {
                            info!(
                                ?token,
                                discarded_rows, "Draining DONE token ending result set"
                            );
                            return Ok(token);
                        }
                        Tokens::ColMetadata(_) => {
                            return Err(crate::error::Error::ProtocolError(
                                "Unexpected COLMETADATA token before the previous result set's DONE while draining".to_string(),
                            ));
                        }
                        other => self.apply_drain_side_effect(other, collected_errors)?,
                    }
                }
            }
        }
    }

    /// Applies the side effects of a non-terminal control token seen while
    /// draining. DONE and COLMETADATA are handled by the callers because they
    /// steer the drain loop; everything else is either recorded or skipped.
    pub(super) fn apply_drain_side_effect(
        &mut self,
        token: Tokens,
        collected_errors: &mut Vec<SqlErrorInfo>,
    ) -> TdsResult<()> {
        match token {
            Tokens::Error(error_token) => {
                info!(?error_token, "Draining ERROR token from stream");
                collected_errors.push(self.record_error_token(&error_token));
            }
            Tokens::Info(info_token) => {
                info!(?info_token, "Draining INFO token from stream");
                self.capture_info_message(&info_token);
            }
            Tokens::EnvChange(t1) => {
                if t1.sub_type == EnvChangeTokenSubType::ResetConnection {
                    self.on_reset_connection_ack();
                }
                self.execution_context
                    .capture_change_property(&t1, &mut self.negotiated_settings)?;
            }
            Tokens::SessionState(session_state) => {
                self.recovery_context
                    .process_session_state(&session_state)?;
            }
            Tokens::ReturnValue(return_value_token) => {
                let return_value = self.finalize_return_value(return_value_token)?;
                self.push_return_value(return_value);
            }
            Tokens::ReturnStatus(return_status) => {
                self.last_return_status = ReturnStatus::Received(return_status.value);
                debug!("Draining RETURNSTATUS");
            }
            // Belongs to a result set the drain discards. Only the token is
            // named: its labels and information types describe the data.
            Tokens::DataClassification(_) => {
                debug!("Skipping DATACLASSIFICATION while draining");
            }
            other => {
                info!(
                    token = Self::token_variant_name(&other),
                    "Skipping token while draining"
                );
            }
        }
        Ok(())
    }

    /// Clears result-local state after ATTENTION handling finishes.
    ///
    /// Whether the transport reached DONE_ATTN or retired the connection, the
    /// cancelled result can no longer be resumed. Retaining its metadata,
    /// timeout, row cursor, or open-batch flag would expose stale state.
    pub(super) fn normalize_after_attention(&mut self) {
        self.prepared_batch = None;
        self.current_metadata = None;
        self.current_decryptor = None;
        self.buffered_row_support = None;
        self.count_map.clear();
        self.last_rows_affected = -1;
        self.dml_result_counts.clear();
        self.clear_return_values();
        self.output_param_ceks.clear();
        self.last_return_status = ReturnStatus::NotReceived;
        self.abort_pending_prepare_capture();
        self.remaining_request_timeout = None;
        self.cancel_handle = None;
        self.active_row_read_state = ActiveRowReadState::Idle;
        self.row_already_positioned = false;
        self.parked_token = None;
        self.current_result_set_has_been_read_till_end = true;
        self.current_result_ended_with_done_in_proc = false;
        self.reset_statement_walk_state();
        self.current_command_ce_setting = ExecutionColumnEncryptionSetting::UseConnectionSetting;
        self.execution_context.set_has_open_batch(false);
    }

    /// Applies connection-level control tokens consumed by an ATTENTION drain.
    ///
    /// Result-local output and status are intentionally discarded: cancellation
    /// normalization clears them, and finalizing an encrypted return value could
    /// fail and retire a stream that already reached DONE_ATTN. The managed
    /// `sp_prepexec` handle is the exception: it is a plain integer needed to
    /// release the server-side prepared statement later.
    pub(super) fn apply_attention_side_effect_with_origin(
        &mut self,
        token: Tokens,
        pre_stamp: bool,
    ) -> TdsResult<()> {
        match token {
            Tokens::Error(error_token) => {
                let _ = self.record_error_token(&error_token);
            }
            Tokens::Info(info_token) => self.capture_info_message(&info_token),
            Tokens::EnvChange(env_change) => {
                if env_change.sub_type == EnvChangeTokenSubType::ResetConnection {
                    self.on_reset_connection_ack_with_origin(pre_stamp);
                }
                self.execution_context
                    .capture_change_property(&env_change, &mut self.negotiated_settings)?;
            }
            Tokens::SessionState(session_state) => {
                self.recovery_context
                    .process_session_state(&session_state)?;
            }
            Tokens::ReturnValue(return_value)
                if self.pending_capture.is_some()
                    && return_value.param_ordinal == 0
                    && return_value.column_metadata.crypto_metadata.is_none()
                    && matches!(&return_value.value, ColumnValues::Int(_)) =>
            {
                self.push_return_value(return_value.into());
            }
            _ => {}
        }
        Ok(())
    }

    /// Applies client-visible session state consumed by the transport's drain.
    ///
    /// The transport must read through DONE_ATTN to realign the wire, but
    /// `TdsClient` still owns transaction, environment, recovery, and reset
    /// acknowledgement state.
    pub(super) fn apply_attention_settlement(
        &mut self,
        settlement: crate::connection::transport::network_transport::AttentionSettlement,
    ) -> bool {
        if settlement.overflowed {
            // Replaying only a prefix of ENVCHANGE/SESSIONSTATE could expose
            // client state that no longer matches the server. Fail closed even
            // though the wire itself reached DONE_ATTN.
            warn!(
                retained_tokens = settlement.retained_token_count(),
                "ATTENTION settlement state exceeded its retention limit"
            );
            self.transport.mark_known_dead();
            return false;
        }
        for (token, pre_stamp) in settlement.into_tokens_with_origin() {
            self.retire_on_server_error_done(&token);
            if let Err(error) = self
                .observe_response_token_with_origin(&token, pre_stamp)
                .and_then(|_| self.apply_attention_side_effect_with_origin(token, pre_stamp))
            {
                warn!(?error, "Failed to apply state from the attention drain");
                self.retire_after_failed_drain(&error);
                return false;
            }
        }
        true
    }

    pub(super) fn consume_attention_settlement(&mut self) -> bool {
        let Some(settlement) = self.transport.take_attention_settlement() else {
            return false;
        };
        self.apply_attention_settlement(settlement)
    }

    /// Finalizes client state after a read ended through cancellation or timeout.
    ///
    /// Every interruptible read surface calls this so settlement tokens are
    /// applied once and the cancelled result is discarded before reuse.
    pub(super) fn settle_interrupted_read(&mut self, error: &crate::error::Error) {
        self.interrupted_read_settled = false;
        if !matches!(
            error,
            crate::error::Error::TimeoutError(_) | crate::error::Error::OperationCancelledError(_)
        ) {
            return;
        }

        let settlement_applied = self.consume_attention_settlement();
        self.normalize_after_attention();
        self.interrupted_read_settled =
            settlement_applied && !self.transport.connection_known_dead();
    }

    /// Reads tokens up to the next result boundary in the response stream.
    ///
    /// With `expose_norow_statements = false` (result-set navigation used by
    /// batch execution and the JS/Python consumers), a no-row statement's DONE
    /// token carrying the MORE flag is skipped so the method advances to the
    /// next COLMETADATA — consecutive no-row statements collapse into the
    /// following row-returning result set.
    ///
    /// With `true` (ODBC statement-wise navigation, matching msodbcsql), a
    /// no-row statement's DONE token can be its own result boundary, returned
    /// as [`ResultBoundaryKind::NoRows`] instead of always being skipped. It is
    /// surfaced only when the statement carries an update count (DONE `COUNT`
    /// on a non-`SQLSELECT` command) or produced an informational message
    /// (PRINT / low-severity RAISERROR);
    /// a pure no-op statement with neither — e.g. a bare `CREATE TABLE` — is
    /// still collapsed into the following result, exactly as in result-set
    /// navigation. This mirrors msodbcsql, which exposes a statement as its own
    /// result iff it returns rows, carries a count, or produced a message. A
    /// DONE reached in this method (without a COLMETADATA earlier in the same
    /// call) always belongs to a no-row statement, because a row-returning
    /// statement's DONE is consumed while its rows are read/drained.
    pub(super) async fn advance_to_result_boundary(&mut self) -> TdsResult<ResultBoundaryKind> {
        // Every error below follows a read — including its two `UsageError`s,
        // both raised on a token already consumed — so each ends a `Continue`
        // walk unless it is a statement error.
        match self.advance_to_result_boundary_inner().await {
            Err(error) => Err(self.end_walk_on_read_error(error)),
            ok => ok,
        }
    }

    pub(super) async fn advance_to_result_boundary_inner(
        &mut self,
    ) -> TdsResult<ResultBoundaryKind> {
        // Tell the COLMETADATA parser whether Always Encrypted was negotiated so
        // it can parse the CEK table and per-column crypto metadata.
        let parser_context = ParserContext::ColumnEncryption(
            self.negotiated_settings.is_column_encryption_supported(),
        );
        let mut loop_count = 0u32;
        // Whether the statement whose DONE we are about to reach produced any
        // informational message. In statement-wise navigation, msodbcsql exposes
        // a statement as its own result when it returns rows, carries a row count
        // (DONE COUNT flag), or produced messages; pure DDL / no-op statements
        // with none of these are collapsed. Tracks messages since the last
        // boundary so a PRINT / low-severity RAISERROR is surfaced individually.
        let mut saw_message = false;

        loop {
            loop_count += 1;

            // Warn when approaching iteration limit to help diagnose issues
            if loop_count.is_multiple_of(1000) {
                debug!(
                    loop_count,
                    "High iteration count in advance_to_result_boundary"
                );
            }

            let token = self.next_response_token(&parser_context).await?;
            // `Tokens` moves into the match below; capture the one distinction
            // the shared DONE arm erases — only an RPC emits DONEINPROC, which
            // never ends the response, whatever its MORE flag says.
            let is_done_in_proc = matches!(token, Tokens::DoneInProc(_));
            match token {
                Tokens::ColMetadata(md) => {
                    info!(?md);
                    self.read_result_set_classification(&md).await?;
                    self.current_result_set_has_been_read_till_end = false;
                    self.current_result_ended_with_done_in_proc = false;
                    // Positioning on a row-returning result: its count is
                    // unavailable on a forward-only cursor. Clear any count
                    // captured from a preceding DONE-only (DML) result in the
                    // same batch so it is not misreported for this SELECT.
                    self.last_rows_affected = -1;
                    self.dml_result_counts.clear();
                    // A new row set has no DONE count until its rows are read.
                    self.last_result_row_count = None;
                    // The failed statement's own DONE did not come first; nothing
                    // later is its completion.
                    self.failed_statement_done_pending = false;
                    // Nor its error-flagged DONEs: those precede the next result
                    // set (live captures show the failing statement's DONEINPROC
                    // before the COLMETADATA, and no enclosing DONEPROC flagged),
                    // so an error-flagged DONE from here on is unpaired.
                    self.statement_error_completion_pending = false;
                    return Ok(ResultBoundaryKind::RowSet(md));
                }
                Tokens::DoneInProc(done) | Tokens::DoneProc(done) | Tokens::Done(done) => {
                    info!(
                        ?done,
                        "Received Done token with has_more={}",
                        done.has_more()
                    );

                    // This DONE ends a no-row statement, which has no row-set
                    // count; drop the previous row set's so it is not read as this
                    // statement's.
                    self.last_result_row_count = None;
                    // A DONE completing a statement error already returned under
                    // `Continue` is not surfaced again as a result — even with a
                    // count, since ERROR and COUNT are independent flags. That is
                    // the first DONE after the error, and also an error-flagged
                    // DONEPROC or DONE that closes the same completion chain: one
                    // error can be reflected by both the inner DONEINPROC and the
                    // enclosing DONEPROC. Read before `validate_done_error`, which
                    // closes the chain.
                    let first_done_after_error =
                        std::mem::take(&mut self.failed_statement_done_pending);
                    let closes_error_chain = !is_done_in_proc
                        && done.has_error()
                        && self.statement_error_completion_pending;
                    let completes_failed_statement = first_done_after_error || closes_error_chain;
                    self.validate_done_error(&done, is_done_in_proc)?;

                    let count = self.count_map.entry(done.cur_cmd).or_insert(0);
                    // Use saturating_add to prevent integer overflow from malicious/corrupted TDS responses
                    *count = count.saturating_add(done.row_count);
                    self.current_result_set_has_been_read_till_end = true;
                    self.current_result_ended_with_done_in_proc = is_done_in_proc;

                    let is_last = Self::done_ends_response(&done, is_done_in_proc);

                    // Capture update counts for `SQLRowCount`. DONE_COUNT on a
                    // SQLSELECT command is not an update-count result.
                    let has_count = done.status.contains(DoneStatus::COUNT);
                    // SQL Server compiles variable assignment (`DECLARE @x int = 1`,
                    // `SET @x = 1`, `SELECT @x = col FROM t`) as a SQLSELECT command
                    // and still sets DONE_COUNT. Neither reference driver exposes
                    // those as update-count results, so neither do we:
                    //   - msodbcsql: `Info != SQLSELECT` (sqlctokn.cpp:2150)
                    //   - .NET SqlClient: `if (curCmd != TdsEnums.SELECT)`
                    //     (TdsParser.cs `TryProcessDone`, "Skip the bogus DONE
                    //     counts sent by the server")
                    //
                    // msodbcsql additionally excludes SQLFETCHCURSOR (0x21) and
                    // SQLDBCC (0xe6) (sqlctokn.cpp:2151-2152); SqlClient does not,
                    // and does not even define those constants. We follow SqlClient
                    // because neither is observable here: no DBCC was found to set
                    // DONE_COUNT, and although `cursor_ops::cursor_fetch` does route
                    // `sp_cursorfetch` through `next_rowset` into this function, a
                    // live SQL Server 2022 tags that DONEINPROC
                    // `status: MORE|COUNT, cur_cmd: 0xc1` — SQLSELECT, already
                    // handled below. `last_rows_affected` measured -1 across block
                    // fetches with and without this guard. Add the variants only if
                    // a capture ever shows 0x21 or 0xe6 arriving with DONE_COUNT.
                    let has_update_count = has_count
                        && done.cur_cmd != CurrentCommand::Select
                        && !completes_failed_statement;
                    if has_update_count {
                        let count = i64::try_from(done.row_count).unwrap_or(i64::MAX);
                        self.last_rows_affected = count;
                        self.dml_result_counts.push(count);
                    }

                    // Statement-wise navigation (msodbcsql parity): this DONE is
                    // a navigable result only if the statement returned an update
                    // count or produced messages. Pure DDL / no-op
                    // statements (no count, no messages) are collapsed, exactly
                    // like result-set navigation, so a batch such as
                    // `CREATE; INSERT; SELECT` exposes the INSERT's row count and
                    // the SELECT, not the bare CREATE. `rows_affected` is
                    // `Some(n)` only for an update-count result.
                    if has_update_count || saw_message {
                        if !has_update_count {
                            // A message-only result carries no count. Clear any
                            // count captured from a preceding statement in the
                            // same batch so it is not re-reported as this
                            // result's `SQLRowCount` — msodbcsql reports -1
                            // here (verified for `UPDATE; PRINT`,
                            // `UPDATE; RAISERROR` and `UPDATE;` followed by a
                            // warning-raising assignment).
                            self.last_rows_affected = -1;
                        }
                        self.execution_context.set_has_open_batch(!is_last);
                        if is_done_in_proc {
                            // What follows may only be the RPC's own trailing
                            // DONEPROC; find out before the caller treats it
                            // as another result.
                            self.settle_rpc_terminator(&parser_context).await?;
                            self.current_result_ended_with_done_in_proc = false;
                        }
                        return Ok(ResultBoundaryKind::NoRows {
                            rows_affected: if has_update_count {
                                Some(done.row_count)
                            } else {
                                None
                            },
                        });
                    }

                    if is_last {
                        info!("DONE ends the response, ending batch");
                        self.execution_context.set_has_open_batch(false);
                        return Ok(ResultBoundaryKind::End);
                    }

                    // More of the response follows. For no-row statements
                    // (PRINT / RAISERROR / DDL / DML) there is no ColMetadata;
                    // in result-set navigation (and for collapsed no-op
                    // statements above) we skip over their DONE token to find
                    // the next result set with ColMetadata (SELECT).
                    info!("The response continues, continuing to look for ColMetadata");

                    // Prevent infinite loops from malicious inputs sending
                    // endless DONE tokens that do not end the response.
                    if loop_count > 10000 {
                        error!(
                            loop_count,
                            "Excessive iterations in advance_to_result_boundary - possible malicious input or protocol violation"
                        );
                        return Err(crate::error::Error::UsageError(
                            "Too many DONE tokens that do not end the response without ColMetadata"
                                .to_string(),
                        ));
                    }
                    continue;
                }
                Tokens::EnvChange(env_change) => {
                    info!(?env_change);
                    if env_change.sub_type == EnvChangeTokenSubType::ResetConnection {
                        self.on_reset_connection_ack();
                    }
                    self.execution_context
                        .capture_change_property(&env_change, &mut self.negotiated_settings)?;
                }
                Tokens::SessionState(session_state) => {
                    self.recovery_context
                        .process_session_state(&session_state)?;
                }
                Tokens::ReturnValue(return_value_token) => {
                    let return_value = self.finalize_return_value(return_value_token)?;
                    self.push_return_value(return_value);
                }
                Tokens::ReturnStatus(return_status) => {
                    self.last_return_status = ReturnStatus::Received(return_status.value);
                    debug!("Received RETURNSTATUS");
                    continue;
                }
                Tokens::Error(error_token) => {
                    info!(?error_token);
                    let first_error = self.record_error_token(&error_token);
                    let mut error_bytes = Self::error_text_bytes(&first_error);
                    let mut all_errors = vec![first_error];
                    let mut continues = self.continues_after(&error_token);
                    if continues {
                        // One failed statement can send several ERROR tokens, with
                        // INFO between them, before its DONE. Read them all so the
                        // statement fails once with every diagnostic, and park the
                        // first token past them for the next call. Parking cannot
                        // overwrite an earlier one: `next_response_token` hands a
                        // parked token back before reading the wire, so the slot is
                        // empty here.
                        //
                        // Three bounds, because the run is fed by the server: errors
                        // kept, the text they hold, and tokens read in all, so a
                        // run of INFO with no DONE cannot spin forever either.
                        let mut tokens_read = 0u32;
                        loop {
                            tokens_read += 1;
                            if tokens_read > MAX_TOKENS_AFTER_STATEMENT_ERROR {
                                return Err(self.abandon_failed_statement(
                                    Self::too_many_tokens_after_statement_error(),
                                ));
                            }
                            // A transport failure here deliberately wins over the
                            // SQL errors collected so far: it decides whether the
                            // connection is retired.
                            let token = match self.next_response_token(&parser_context).await {
                                Ok(token) => token,
                                Err(error) => {
                                    return Err(self.abandon_failed_statement(error));
                                }
                            };
                            match token {
                                Tokens::Error(next_error) => {
                                    if all_errors.len() >= MAX_ERRORS_PER_FAILED_STATEMENT {
                                        return Err(self.abandon_failed_statement(
                                            Self::too_many_errors_for_one_statement(),
                                        ));
                                    }
                                    debug!(?next_error);
                                    let error = self.record_error_token(&next_error);
                                    error_bytes += Self::error_text_bytes(&error);
                                    if error_bytes > MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT {
                                        return Err(self.abandon_failed_statement(
                                            Self::too_much_error_text_for_one_statement(),
                                        ));
                                    }
                                    all_errors.push(error);
                                    if !self.continues_after(&next_error) {
                                        continues = false;
                                        break;
                                    }
                                }
                                Tokens::Info(info_token) => {
                                    debug!(?info_token);
                                    self.capture_info_message(&info_token);
                                }
                                other => {
                                    self.parked_token = Some(Box::new(other));
                                    break;
                                }
                            }
                        }
                    }
                    if continues {
                        return Err(self.statement_error_keeping_batch_open(all_errors));
                    }
                    let drain_result = self.drain_stream().await;
                    // Reset batch state before propagating: the error terminates
                    // the batch regardless of whether the drain fully consumed
                    // it, so a subsequent `next_row` / `advance` must not pass
                    // the `maybe_has_unread_rows` guard and read a stream we have
                    // given up on (mirrors `handle_row_read_token`).
                    self.execution_context.set_has_open_batch(false);
                    self.current_result_set_has_been_read_till_end = true;
                    self.current_metadata = None;
                    match drain_result {
                        Ok(mut drain_errors) => all_errors.append(&mut drain_errors),
                        Err(e) => {
                            warn!(error = ?e, "Drain after statement error failed; retiring the connection");
                            // The SQL error still surfaces to the caller, but the
                            // stream is now desynchronized. Without this the error
                            // returns as `SqlServerError`, which callers treat as a
                            // healthy connection reporting a failed statement.
                            self.retire_after_failed_drain(&e);
                        }
                    }
                    return Err(crate::error::Error::from_sql_errors(all_errors));
                }
                Tokens::Info(info_token) => {
                    info!(?info_token);
                    self.capture_info_message(&info_token);
                    // Marks the current statement as message-bearing so
                    // statement-wise navigation surfaces it as its own result.
                    saw_message = true;
                    continue;
                }
                Tokens::TabName | Tokens::ColInfo => {
                    continue;
                }
                // Classification is read with its COLMETADATA (see
                // `read_result_set_classification`); one reaching here does not
                // follow a COLMETADATA, so it belongs to no result set.
                Tokens::DataClassification(_) => {
                    continue;
                }
                _ => {
                    let token = Self::token_variant_name(&token);
                    info!(token, "Unexpected token in advance_to_result_boundary");
                    return Err(UsageError(format!(
                        "Unexpected token while moving to next result boundary: {token}"
                    )));
                }
            }
        }
    }

    /// Positions on the next **row-returning** result set, collapsing (skipping)
    /// any no-row statements, and returns its column metadata — or `None` at end
    /// of batch. Internal helper for paths that only consume row sets (e.g.
    /// reading the result sets of `sp_describe_parameter_encryption`).
    #[instrument(skip(self), level = "debug", name = "next_rowset")]
    pub(crate) async fn next_rowset(&mut self) -> TdsResult<Option<Arc<ColMetadataToken>>> {
        loop {
            match self.advance_to_result_boundary().await? {
                ResultBoundaryKind::RowSet(md) => return Ok(Some(md)),
                // A no-row statement can also be the *last* thing in the
                // response — a terminal DONE with a count, or an RPC whose
                // terminator the look-ahead already consumed. Reading on would
                // block on a token that is never coming, so honour the same
                // guard `advance` applies.
                ResultBoundaryKind::NoRows { .. } => {
                    if !self.execution_context.has_open_batch() {
                        return Ok(None);
                    }
                }
                ResultBoundaryKind::End => return Ok(None),
            }
        }
    }

    /// Applies a [`ResultBoundaryKind`] to the client's current-result state and
    /// maps it to the public [`StatementResult`] returned by
    /// [`execute`](Self::execute) and [`advance`](Self::advance).
    pub(super) fn apply_result_boundary(
        &mut self,
        boundary: ResultBoundaryKind,
    ) -> StatementResult {
        match boundary {
            ResultBoundaryKind::RowSet(md) => {
                self.current_metadata = Some(md);
                self.execution_context.set_has_open_batch(true);
                self.current_result_set_has_been_read_till_end = false;
                self.current_result_ended_with_done_in_proc = false;
                StatementResult::Rows
            }
            ResultBoundaryKind::NoRows { rows_affected } => {
                // A no-row statement has zero columns; `has_open_batch` was set
                // by `advance_to_result_boundary` from whether its DONE ended
                // the response.
                self.current_metadata = None;
                StatementResult::NoRows { rows_affected }
            }
            ResultBoundaryKind::End => {
                self.current_metadata = None;
                self.execution_context.set_has_open_batch(false);
                self.current_result_set_has_been_read_till_end = true;
                StatementResult::End
            }
        }
    }

    /// Returns `true` while the current batch still has unconsumed results (a
    /// positioned result set, or further statements to navigate to).
    /// Used by the ODBC layer to decide whether the connection stays busy after
    /// positioning on a no-row statement result.
    ///
    /// A token parked by the RPC-terminator look-ahead is covered without being
    /// inspected here: parking means the terminal DONEPROC was not reached, so
    /// the flag this reads is still set.
    pub fn has_open_batch(&self) -> bool {
        self.execution_context.has_open_batch()
    }

    /// Reads the next response token, replaying one parked by the RPC-terminator
    /// look-ahead before touching the wire.
    ///
    /// A parked token was already timed and observed when it was first read, so
    /// it is replayed as-is; re-observing it would charge one token's evidence
    /// to the reset acknowledgement twice.
    #[inline]
    pub(super) async fn next_response_token(
        &mut self,
        parser_context: &ParserContext,
    ) -> TdsResult<Tokens> {
        if let Some(token) = self.parked_token.take() {
            return Ok(*token);
        }
        #[cfg(feature = "test-util")]
        if self.reset_ack_filter.is_some() {
            return self
                .next_response_token_with_ack_filter(parser_context)
                .await;
        }
        let start = self.request_timeout_start();
        let result = self
            .transport
            .receive_token(
                parser_context,
                self.remaining_request_timeout,
                self.cancel_handle.as_ref(),
            )
            .await;
        self.accept_response_token(start, result)
    }

    #[cfg(feature = "test-util")]
    pub(super) async fn next_response_token_with_ack_filter(
        &mut self,
        parser_context: &ParserContext,
    ) -> TdsResult<Tokens> {
        loop {
            let start = self.request_timeout_start();
            let result = self
                .transport
                .receive_token(
                    parser_context,
                    self.remaining_request_timeout,
                    self.cancel_handle.as_ref(),
                )
                .await;
            if self.reset_pending()
                && let Ok(token) = &result
                && self
                    .reset_ack_filter
                    .as_mut()
                    .expect("installed ACK filter")
                    .suppress(token)
            {
                if let Some(start) = start {
                    self.update_remaining_timeout(start);
                }
                continue;
            }
            return self.accept_response_token(start, result);
        }
    }

    /// [`next_response_token`](Self::next_response_token) for a procedure-tail
    /// token the look-ahead found whole in the buffer. Reading it needs no I/O,
    /// so it runs without the cancel handle: a cancellation that lands now is
    /// seen by the next look-ahead, instead of sending ATTENTION for bytes
    /// already received.
    pub(super) async fn next_buffered_tail_token(
        &mut self,
        parser_context: &ParserContext,
    ) -> TdsResult<Tokens> {
        if let Some(token) = self.parked_token.take() {
            return Ok(*token);
        }
        let start = self.request_timeout_start();
        let result = self
            .transport
            .receive_token(parser_context, self.remaining_request_timeout, None)
            .await;
        self.accept_response_token(start, result)
    }

    /// Charges a read to the request's timeout and observes the token it
    /// returned, settling the read when it failed.
    #[inline]
    pub(super) fn accept_response_token(
        &mut self,
        start: Option<Instant>,
        result: TdsResult<Tokens>,
    ) -> TdsResult<Tokens> {
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        let token = match result {
            Ok(token) => token,
            Err(error) => return Err(self.fail_read(error)),
        };
        if let Tokens::ColMetadata(metadata) = &token
            && self.negotiated_json_version().is_none()
            && metadata
                .columns
                .iter()
                .any(|column| column.data_type == TdsDataType::Json)
        {
            // Session recovery cannot repair a protocol violation.
            self.recovery_context.session_recovery_negotiated = false;
            return Err(
                self.abandon_failed_statement(crate::error::Error::ConnectionClosed(
                    "Native JSON result received without JSON feature negotiation".to_string(),
                )),
            );
        }
        self.retire_on_server_error_done(&token);
        if let Err(error) = self
            .observe_response_token(&token)
            .and_then(|()| self.observe_prepared_batch_done(&token))
        {
            return Err(self.end_walk_on_read_error(error));
        }
        Ok(token)
    }

    /// Reads the DATACLASSIFICATION that may directly follow `metadata`'s
    /// COLMETADATA and attaches it to that result set.
    ///
    /// Every COLMETADATA that can become `current_metadata` passes through
    /// here, so an unclassified result set replaces any earlier
    /// classification with none.
    pub(super) async fn read_result_set_classification(
        &mut self,
        metadata: &Arc<ColMetadataToken>,
    ) -> TdsResult<()> {
        let classification = if self.transport.may_receive_data_classification() {
            let context = ParserContext::ColumnMetadata(Arc::clone(metadata), None);
            let start = self.request_timeout_start();
            // Boxed so only connections that negotiated the feature pay for
            // this future, rather than every result-set walk carrying it.
            let result = Box::pin(self.transport.receive_data_classification(
                &context,
                self.remaining_request_timeout,
                self.cancel_handle.as_ref(),
            ))
            .await;
            if let Some(start) = start {
                self.update_remaining_timeout(start);
            }
            let result = result.map(|classification| {
                classification.and_then(|classification| {
                    Self::check_classification_columns(classification, metadata)
                })
            });
            match result {
                Ok(classification) => classification,
                Err(error) => {
                    let error = self.fail_read(error);
                    // `fail_read` has retired the connection for a rejected
                    // token and for any error under `Continue`. A reader error
                    // under `Abort` still leaves the reader inside a token with
                    // no length prefix, and before the first result boundary no
                    // batch is open for a later drain to fail on, so it is
                    // retired here. The repeat for the other cases is harmless.
                    if !matches!(
                        error,
                        crate::error::Error::TimeoutError(_)
                            | crate::error::Error::OperationCancelledError(_)
                    ) {
                        self.retire_after_failed_drain(&error);
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        self.current_data_classification = classification.map(|classification| {
            Box::new(ResultSetClassification {
                metadata: Arc::clone(metadata),
                classification,
            })
        });
        Ok(())
    }

    /// Keeps a classification that covers at most the result set's columns.
    ///
    /// [MS-TDS] 2.2.7.5 has `NumResultSetColumns` either 0 or the COLMETADATA
    /// `Count`, but for a STATIC or FAST_FORWARD server cursor SQL Server
    /// classifies only the selected columns and not the trailing ROWSTAT
    /// column it adds (checked against SQL Server 2022), so fewer entries are
    /// accepted and the trailing columns are left unclassified. msodbcsql,
    /// SqlClient and JDBC do not check the count at all. More entries than
    /// columns cannot be mapped to them, so that classification is dropped.
    /// The token was read whole, so the stream is still synchronized and the
    /// connection stays usable.
    pub(super) fn check_classification_columns(
        classification: DataClassificationMetadata,
        metadata: &ColMetadataToken,
    ) -> Option<DataClassificationMetadata> {
        let columns = classification.columns().len();
        if columns > usize::from(metadata.column_count) {
            warn!(
                classified = columns,
                result_columns = metadata.column_count,
                "Dropping DATACLASSIFICATION that classifies more columns than the result set has"
            );
            return None;
        }
        Some(classification)
    }

    /// Resolves whether an RPC response has anything left after the no-row
    /// result just positioned on, closing the batch when it does not.
    ///
    /// A `DONEINPROC` never ends the response, because the RPC's own `DONEPROC`
    /// still follows it (MS-TDS 2.2.7.7), so it cannot tell "another statement
    /// result is coming" from "that was the last one". SQL Server sets MORE on
    /// every one, including a failed statement's (2019 and 2025 captures); the
    /// look-ahead runs whatever the flag says. Resolving that ambiguity here
    /// lets every caller distinguish an exhausted RPC from one with another
    /// result still available.
    ///
    /// Anything that is not the terminator is parked for the next read, so the
    /// look-ahead never consumes a result the caller has yet to navigate to.
    /// The response-tail control tokens that precede `DONEPROC` are absorbed
    /// exactly as the main loop absorbs them.
    ///
    /// Every error exit ends the batch, so no caller can propagate a tail
    /// failure over a batch nothing will finish reading.
    ///
    /// Unlike msodbcsql's short, non-failing single-byte peek, this consumes the
    /// trailer under the request's remaining timeout. An expiry therefore fails
    /// the request after the attention acknowledgement restores synchronization;
    /// the connection remains reusable.
    pub(super) async fn settle_rpc_terminator(
        &mut self,
        parser_context: &ParserContext,
    ) -> TdsResult<()> {
        if self.prepared_batch.is_some() {
            return self.settle_prepared_batch_terminator(parser_context).await;
        }
        let mut processing_error = None;
        let mut loop_count = 0u32;
        loop {
            loop_count += 1;
            if loop_count > 10000 {
                let error = crate::error::Error::ProtocolError(
                    "Too many RPC trailer tokens without terminal DONEPROC".to_string(),
                );
                self.fail_rpc_terminator_look_ahead(&error);
                return Err(error);
            }

            let token = match self.next_response_token(parser_context).await {
                Ok(token) => token,
                Err(error) => {
                    self.fail_rpc_terminator_look_ahead(&error);
                    return Err(error);
                }
            };
            match token {
                Tokens::ReturnStatus(return_status) => {
                    self.last_return_status = ReturnStatus::Received(return_status.value);
                }
                Tokens::ReturnValue(return_value_token) => {
                    match self.finalize_return_value(return_value_token) {
                        Ok(return_value) => self.push_return_value(return_value),
                        Err(error) => {
                            processing_error.get_or_insert(error);
                        }
                    };
                }
                Tokens::EnvChange(env_change) => {
                    if env_change.sub_type == EnvChangeTokenSubType::ResetConnection {
                        self.on_reset_connection_ack();
                    }
                    if let Err(error) = self
                        .execution_context
                        .capture_change_property(&env_change, &mut self.negotiated_settings)
                    {
                        processing_error.get_or_insert(error);
                    }
                }
                Tokens::SessionState(session_state) => {
                    if let Err(error) = self.recovery_context.process_session_state(&session_state)
                    {
                        processing_error.get_or_insert(error);
                    }
                }
                Tokens::DoneProc(done) if done.ends_response() && !done.has_error() => {
                    self.remaining_request_timeout = None;
                    self.cancel_handle = None;
                    self.execution_context.set_has_open_batch(false);
                    return processing_error.map_or(Ok(()), Err);
                }
                // A statement DONE that navigation collapses: no count, no error,
                // and no message ahead of it (a message is parked above). A
                // procedure called from a prepared or parameterized batch puts
                // its EXEC statement's DONEINPROC between the row set's and the
                // return tokens; msodbcsql reads through it to deliver output
                // parameters on the fetch that ends the row set. It stops at a
                // counted one, even SELECT-tagged (a `SET @v = ...` under
                // NOCOUNT OFF), and leaves the outputs to the terminal
                // SQLMoreResults (both measured on 18.07.0001). MS-TDS 2.2.7.7
                // says DONEPROC or DONEINPROC follows; SQL Server sends the
                // wrapper's RETURNSTATUS — see docs/protocols/spec-ambiguities.md.
                Tokens::DoneInProc(done)
                    if done.has_more()
                        && !done.has_count()
                        && !done.status.intersects(
                            DoneStatus::ERROR | DoneStatus::ATTN | DoneStatus::SERVER_ERROR,
                        ) =>
                {
                    let count = self.count_map.entry(done.cur_cmd).or_insert(0);
                    *count = count.saturating_add(done.row_count);
                }
                other => {
                    self.parked_token = Some(Box::new(other));
                    return match processing_error {
                        None => Ok(()),
                        Some(error) => Err(self.abandon_after_tail_failure(error).await),
                    };
                }
            }
        }
    }

    /// Ends the batch after a tail token failed to process, keeping the rule
    /// "a tail failure always ends the batch" with the loop that breaks it.
    ///
    /// The look-ahead parked whatever it could not process, so the rest of the
    /// response is unread and nothing will come back for it. Leaving the batch
    /// open masks the returned error behind `ALREADY_EXECUTING_ERROR` on every
    /// later command for the whole connection.
    pub(super) async fn abandon_after_tail_failure(
        &mut self,
        error: crate::error::Error,
    ) -> crate::error::Error {
        if self.execution_context.has_open_batch() {
            if let Err(drain_error) = self.drain_stream_or_retire().await {
                warn!(error = ?drain_error, "Drain after an RPC tail failure failed");
            }
            self.execution_context.set_has_open_batch(false);
        }
        error
    }

    pub(super) fn fail_rpc_terminator_look_ahead(&mut self, error: &crate::error::Error) {
        self.execution_context.set_has_open_batch(false);
        self.remaining_request_timeout = None;
        self.cancel_handle = None;
        let attention_error = matches!(
            error,
            crate::error::Error::TimeoutError(_) | crate::error::Error::OperationCancelledError(_)
        );
        if attention_error && self.transport.connection_known_dead() {
            // ATTENTION did not restore a message boundary. Reconnecting would
            // hide failed cancellation cleanup, so do not recover this session.
            self.recovery_context.session_recovery_negotiated = false;
        } else if !attention_error {
            self.retire_after_failed_drain(error);
        }
    }

    /// Returns `true` when an open result batch or streamed write blocks a new command.
    pub fn command_is_busy(&self) -> bool {
        self.execution_context.has_open_batch()
            || !matches!(self.streamed_write_state, StreamedWriteState::Idle)
    }

    /// Returns `true` when the client is currently positioned on a row-returning
    /// result set (the last [`execute`](Self::execute) / [`advance`](Self::advance)
    /// returned [`StatementResult::Rows`]). Row-reading via the [`ResultSet`] API
    /// is only meaningful in this state.
    pub fn on_rows(&self) -> bool {
        self.current_metadata.is_some()
    }

    /// Positions on the first navigable result after a request has been sent to
    /// the wire. Shared tail of the `execute*` entry points.
    pub(super) async fn position_on_first_result(&mut self) -> TdsResult<StatementResult> {
        let boundary = self.advance_to_result_boundary().await?;
        Ok(self.apply_result_boundary(boundary))
    }

    /// Advances to the next navigable result in the current batch, draining any
    /// unread rows of the current result set first. Returns
    /// [`StatementResult::End`] when the batch is exhausted.
    ///
    /// This is the lossless, statement-wise "next": each DML count, message-only
    /// statement, and row set is surfaced individually (matching msodbcsql's
    /// `SQLMoreResults`). Use [`advance_to_rows()`](Self::advance_to_rows) to
    /// skip straight to the next row-returning result set.
    ///
    /// Under [`BatchErrorMode::Continue`] a failed statement is returned here as
    /// [`SqlServerError`](crate::error::Error::SqlServerError) with the batch
    /// still open; call `advance` again to move past it.
    #[instrument(skip(self), level = "info")]
    pub async fn advance(&mut self) -> TdsResult<StatementResult> {
        // Moving on ends the previous row set's count and classification, on
        // every path below; the next COLMETADATA brings its own.
        self.last_result_row_count = None;
        self.current_data_classification = None;
        if !self.has_open_batch() {
            return Ok(StatementResult::End);
        }
        if self.prepared_batch.is_some() {
            return self.advance_prepared_batch().await;
        }
        if self.maybe_has_unread_rows()
            && let Err(error) = self.drain_rows().await
        {
            self.abort_pending_prepare_capture();
            return Err(error);
        }
        // The drain read the skipped row set's DONE; its count is not this result's.
        self.last_result_row_count = None;
        // Draining the current result set may have consumed the batch's final
        // DONE token (has_more=false), which closes the batch. If so there is
        // nothing left on the wire to advance to; reading again would block
        // forever waiting for a token that never arrives.
        if !self.has_open_batch() {
            return Ok(StatementResult::End);
        }
        match self.position_on_first_result().await {
            Ok(result) => Ok(result),
            Err(error) => {
                self.abort_pending_prepare_capture();
                Err(error)
            }
        }
    }

    /// Advances to the next **row-returning** result set, collapsing (skipping)
    /// no-row statements (DML counts / message-only statements). Returns `true`
    /// when positioned on rows, or `false` at end of batch. This is the
    /// "give me the next rowset" convenience for consumers that don't care about
    /// per-statement counts — the equivalent of ADO.NET's `NextResult`.
    #[instrument(skip(self), level = "info")]
    pub async fn advance_to_rows(&mut self) -> TdsResult<bool> {
        loop {
            match self.advance().await? {
                StatementResult::Rows => return Ok(true),
                StatementResult::NoRows { .. } => continue,
                StatementResult::End => return Ok(false),
            }
        }
    }

    /// Reads the rest of a statement whose error was just returned under
    /// [`BatchErrorMode::Continue`] — environment changes and messages up to the
    /// DONE that ends it — and returns whether later results follow.
    ///
    /// The error is returned before that DONE, so until it is read
    /// [`has_open_batch`](Self::has_open_batch) reports `true` even when the
    /// failed statement was the batch's last, and the connection cannot take
    /// another request. A statement inside `EXEC` or `sp_executesql` ends with
    /// DONEINPROC, and the procedure's RETURNSTATUS and closing DONEPROC belong
    /// to the same completion. Nothing of the next statement is read: any other
    /// token, or a DONE carrying its own update count, is left for
    /// [`advance`](Self::advance) with the batch kept open. An error returned
    /// from a row set comes after the row set's own DONE, so only the procedure
    /// tail after a DONEINPROC is left to read.
    ///
    /// The procedure's tail is read only as far as it arrives within
    /// [`PROCEDURE_TAIL_WAIT`], one whole token at a time. A later statement of
    /// the procedure may still be running, and waiting for it would hold the
    /// error back, or let the request's timeout abandon a batch that is still
    /// valid. Like msodbcsql's look-ahead, the wait neither fails the request
    /// nor counts against its timeout; whatever has not arrived whole when it
    /// ends stays unread, with the batch open for `advance`. A cancellation ends
    /// the look-ahead the same way, whether or not the tail has arrived, and is
    /// left to the caller, as msodbcsql returns the error and settles the
    /// cancellation afterwards.
    pub async fn complete_failed_statement(&mut self) -> TdsResult<bool> {
        let in_procedure_tail = if self.failed_statement_done_pending {
            false
        } else if self.failed_row_set_ended_in_procedure() {
            true
        } else {
            return Ok(self.has_open_batch());
        };
        match self
            .complete_failed_statement_inner(in_procedure_tail)
            .await
        {
            Err(error) => Err(self.end_walk_on_read_error(error)),
            ok => ok,
        }
    }

    /// Whether the error just returned came from a row set that ended on a
    /// DONEINPROC: the error chain that DONEINPROC left open is still pending,
    /// and the enclosing procedure's tail is unread.
    pub(super) fn failed_row_set_ended_in_procedure(&self) -> bool {
        self.statement_error_completion_pending
            && self.current_result_ended_with_done_in_proc
            && self.has_open_batch()
    }

    /// Whether the next token is a whole token of the failed statement's
    /// procedure tail, waiting for one until `deadline` at most. Nothing is
    /// read, and the time waited is not charged to the request's timeout. A
    /// cancellation, signalled before or during the wait, ends the look-ahead
    /// even when the tail has arrived, leaving the batch for the caller to
    /// settle; the wait returns at once once it is signalled.
    pub(super) async fn procedure_tail_token_by(&mut self, deadline: Instant) -> TdsResult<bool> {
        if self.parked_token.is_some() {
            return Ok(true);
        }
        let wait = deadline.saturating_duration_since(Instant::now());
        match self
            .transport
            .wanted_token_within(wait, self.cancel_handle.as_ref(), is_procedure_tail_token)
            .await
        {
            Ok(arrived) => Ok(arrived
                && !self
                    .cancel_handle
                    .as_ref()
                    .is_some_and(|handle| handle.cancel_token.is_cancelled())),
            Err(error) => Err(self.fail_read(error)),
        }
    }

    pub(super) async fn complete_failed_statement_inner(
        &mut self,
        mut in_procedure_tail: bool,
    ) -> TdsResult<bool> {
        let parser_context = ParserContext::ColumnEncryption(
            self.negotiated_settings.is_column_encryption_supported(),
        );
        let mut tail_deadline = None;
        loop {
            if in_procedure_tail {
                let wait = self
                    .remaining_request_timeout
                    .map_or(PROCEDURE_TAIL_WAIT, |remaining| {
                        remaining.min(PROCEDURE_TAIL_WAIT)
                    });
                let deadline = *tail_deadline.get_or_insert_with(|| Instant::now() + wait);
                if !self.procedure_tail_token_by(deadline).await? {
                    return Ok(true);
                }
            }
            let token = if in_procedure_tail {
                self.next_buffered_tail_token(&parser_context).await?
            } else {
                self.next_response_token(&parser_context).await?
            };
            match token {
                Tokens::DoneInProc(done) if !in_procedure_tail => {
                    // A DONEINPROC never ends the response, even with MORE
                    // clear: the procedure's DONEPROC is still to come.
                    self.settle_failed_statement_done(&done, true)?;
                    in_procedure_tail = true;
                }
                Tokens::DoneProc(done) | Tokens::Done(done)
                    if !in_procedure_tail || self.closes_procedure_tail(&done) =>
                {
                    self.settle_failed_statement_done(&done, false)?;
                    return Ok(self.has_open_batch());
                }
                Tokens::ReturnStatus(return_status) if in_procedure_tail => {
                    self.last_return_status = ReturnStatus::Received(return_status.value);
                }
                // Connection state, handled as `advance` would wherever it
                // arrives; it reports no result.
                Tokens::EnvChange(env_change) => {
                    info!(?env_change);
                    if env_change.sub_type == EnvChangeTokenSubType::ResetConnection {
                        self.on_reset_connection_ack();
                    }
                    self.execution_context
                        .capture_change_property(&env_change, &mut self.negotiated_settings)?;
                }
                Tokens::SessionState(session_state) => {
                    self.recovery_context
                        .process_session_state(&session_state)?;
                }
                // A message after the procedure's DONEINPROC may start the next
                // statement, which `advance` reports as a result of its own.
                Tokens::Info(info_token) if !in_procedure_tail => {
                    info!(?info_token);
                    self.capture_info_message(&info_token);
                }
                other => {
                    self.parked_token = Some(Box::new(other));
                    return Ok(true);
                }
            }
        }
    }

    /// Whether a DONEPROC or DONE after the failed statement's DONEINPROC closes
    /// its procedure rather than reporting a result of its own: `advance`
    /// surfaces an update count unless the DONE closes the error chain.
    pub(super) fn closes_procedure_tail(&self, done: &DoneToken) -> bool {
        let update_count =
            done.status.contains(DoneStatus::COUNT) && done.cur_cmd != CurrentCommand::Select;
        !update_count || (done.has_error() && self.statement_error_completion_pending)
    }

    /// Accounts for a DONE that completes the failed statement, as `advance`
    /// would, without surfacing it as a result.
    pub(super) fn settle_failed_statement_done(
        &mut self,
        done: &DoneToken,
        is_done_in_proc: bool,
    ) -> TdsResult<()> {
        info!(?done, is_done_in_proc, "Completed the failed statement");
        self.failed_statement_done_pending = false;
        self.validate_done_error(done, is_done_in_proc)?;
        let count = self.count_map.entry(done.cur_cmd).or_insert(0);
        *count = count.saturating_add(done.row_count);
        self.last_result_row_count = None;
        self.current_result_set_has_been_read_till_end = true;
        self.current_result_ended_with_done_in_proc = is_done_in_proc;
        if Self::done_ends_response(done, is_done_in_proc) {
            self.execution_context.set_has_open_batch(false);
        }
        Ok(())
    }

    /// Settles the protocol-only tail after an exhausted RPC row set.
    ///
    /// SQL Server RPC responses can end a row set with `DONE_MORE`, then emit
    /// RETURNVALUE/RETURNSTATUS tokens and a terminal DONEPROC. For a
    /// `DONEINPROC`, `settle_rpc_terminator`
    /// consumes only that control-token tail and parks the first non-tail token
    /// for [`advance`](Self::advance). Plain batch DONE tokens are never probed.
    ///
    /// The `DONEINPROC` gate is msodbcsql's: `OnDone` probes the tail only for
    /// `RS_SELECTION && DONEINPROC && DONE_MORE` (`sqlctokn.cpp:2208-2240`).
    /// Widening it to every DONE would make an ordinary multi-statement batch
    /// block here on the next statement's result.
    ///
    /// Returns `true` only when the batch is fully exhausted.
    pub async fn complete_current_result(&mut self) -> TdsResult<bool> {
        if !self.current_result_set_has_been_read_till_end {
            return Ok(false);
        }
        if !self.execution_context.has_open_batch() {
            return Ok(true);
        }
        if !self.current_result_ended_with_done_in_proc {
            return Ok(false);
        }

        let parser_context = ParserContext::ColumnEncryption(
            self.negotiated_settings.is_column_encryption_supported(),
        );
        if let Err(error) = self.settle_rpc_terminator(&parser_context).await {
            self.current_metadata = None;
            self.abort_pending_prepare_capture();
            return Err(error);
        }
        Ok(!self.execution_context.has_open_batch())
    }

    /// [`complete_current_result`](Self::complete_current_result) without
    /// entering an async runtime, when it needs no I/O.
    ///
    /// The RPC tail is settled here only when every token of it — RETURNVALUE
    /// and RETURNSTATUS tokens and the terminal DONEPROC — is already in the
    /// current packet. Anything else the async look-ahead would park or process
    /// (an encrypted or unsupported RETURNVALUE, ENVCHANGE, the next result, a
    /// DONEPROC with MORE or ERROR) returns [`CursorPoll::Pending`], which
    /// consumes nothing.
    pub fn try_complete_current_result(&mut self) -> TdsResult<CursorPoll<bool>> {
        if !self.current_result_set_has_been_read_till_end {
            return Ok(CursorPoll::Ready(false));
        }
        if !self.execution_context.has_open_batch() {
            return Ok(CursorPoll::Ready(true));
        }
        if !self.current_result_ended_with_done_in_proc {
            return Ok(CursorPoll::Ready(false));
        }
        if self.prepared_batch.is_some()
            || self.parked_token.is_some()
            || self
                .cancel_handle
                .as_ref()
                .is_some_and(|handle| handle.cancel_token.is_cancelled())
        {
            return Ok(CursorPoll::Pending);
        }
        #[cfg(feature = "test-util")]
        if self.reset_ack_filter.is_some() {
            return Ok(CursorPoll::Pending);
        }

        if !self.buffered_rpc_tail_is_whole() {
            return Ok(CursorPoll::Pending);
        }

        // The pre-scan leaves tails containing DONEINPROC to the async reader.
        while let Some((token, length)) = self.transport.peek_buffered_tail_token(0)
            && Self::is_sync_rpc_tail_token(&token)
        {
            let start = self.request_timeout_start();
            let ends_response = Self::ends_response(&token);
            let consumed = self
                .transport
                .consume_buffered_token(length, ends_response)
                .map_err(Self::buffered_read_error);
            if let Some(start) = start {
                self.update_remaining_timeout(start);
            }
            if let Err(error) = consumed.and_then(|()| self.observe_response_token(&token)) {
                let error = self.end_walk_on_read_error(error);
                self.fail_rpc_terminator_look_ahead(&error);
                self.current_metadata = None;
                self.abort_pending_prepare_capture();
                return Err(error);
            }
            match token {
                Tokens::ReturnStatus(return_status) => {
                    self.last_return_status = ReturnStatus::Received(return_status.value);
                }
                Tokens::ReturnValue(mut return_value_token) => {
                    // Plaintext, so `finalize_return_value` would only restore
                    // the name and convert it.
                    self.restore_output_param_name(&mut return_value_token);
                    self.push_return_value(return_value_token.into());
                }
                Tokens::DoneProc(_) => {
                    self.remaining_request_timeout = None;
                    self.cancel_handle = None;
                    self.execution_context.set_has_open_batch(false);
                    return Ok(CursorPoll::Ready(true));
                }
                _ => break,
            }
        }
        Err(crate::error::Error::ImplementationError(
            "Buffered RPC tail changed between its scan and its read".to_string(),
        ))
    }

    /// Whether the RPC tail up to its final DONEPROC is in the current packet
    /// and every token of it is one [`Self::is_sync_rpc_tail_token`] admits.
    fn buffered_rpc_tail_is_whole(&self) -> bool {
        let mut offset = 0;
        while let Some((token, length)) = self.transport.peek_buffered_tail_token(offset)
            && Self::is_sync_rpc_tail_token(&token)
        {
            if matches!(token, Tokens::DoneProc(_)) {
                return true;
            }
            offset += length;
        }
        false
    }

    /// A procedure-tail token the synchronous reader can consume.
    /// DONEINPROC read-through belongs to `settle_rpc_terminator`.
    /// An encrypted RETURNVALUE is excluded
    /// because decrypting it can fail; `buffered_return_value_token` never
    /// yields one, and this keeps both loops of the reader from relying on that.
    fn is_sync_rpc_tail_token(token: &Tokens) -> bool {
        match token {
            Tokens::ReturnStatus(_) => true,
            Tokens::ReturnValue(value) => value.column_metadata.crypto_metadata.is_none(),
            Tokens::DoneProc(done) => done.ends_response() && !done.has_error(),
            _ => false,
        }
    }

    /// This functions returns to the next row in the result set.
    /// If there are no more rows, it returns None.
    // Not instrumented: the span pushes ResultSet::next_row over the 4 KiB
    // hot-path future budget. Successful rows still emit `Row Received`.
    pub(crate) async fn get_next_row(&mut self) -> TdsResult<Option<Vec<ColumnValues>>> {
        let col_count = self
            .current_metadata
            .as_ref()
            .map(|m| m.columns.len())
            .unwrap_or(0);
        let mut writer = DefaultRowWriter::new(col_count);
        if self.next_row_into(&mut writer).await? {
            Ok(Some(writer.take_row()))
        } else {
            Ok(None)
        }
    }

    /// Returns `true` when transparent parameter encryption should be attempted:
    /// the connection requested Always Encrypted and the server acknowledged the
    /// feature during login.
    pub(super) fn should_encrypt_parameters(&self) -> bool {
        self.negotiated_settings.is_column_encryption_supported()
            && self.effective_command_ce_setting() == ExecutionColumnEncryptionSetting::Enabled
    }

    /// Validate against the live session after recovery, before any RPC writes
    /// (including an Always Encrypted describe request).
    pub(in crate::connection) fn ensure_parameter_features_supported<'p>(
        &self,
        params: impl IntoIterator<Item = &'p RpcParameter>,
    ) -> TdsResult<()> {
        let vector_version = self.negotiated_settings.vector_version();
        for param in params {
            param.ensure_vector_version_supported(vector_version)?;
            self.ensure_force_column_encryption_supported([param])?;
        }
        Ok(())
    }

    /// Enforces the ForceColumnEncryption precondition: if any supplied parameter
    /// requires encryption but Always Encrypted is not enabled for this command,
    /// fail rather than sending it as plaintext. The per-parameter downgrade
    /// check (server reports the column plaintext) is enforced separately in
    /// [`apply_parameter_encryption`](Self::apply_parameter_encryption).
    pub(super) fn ensure_force_column_encryption_supported<'p>(
        &self,
        params: impl IntoIterator<Item = &'p RpcParameter>,
    ) -> TdsResult<()> {
        if !self.should_encrypt_parameters()
            && params.into_iter().any(|p| p.force_column_encryption())
        {
            return Err(crate::error::Error::UsageError(
                "A parameter has ForceColumnEncryption set, but Always Encrypted is not enabled \
                 for this command; enable column encryption on the connection, or clear the flag."
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Returns `true` when the connection negotiated Always Encrypted and
    /// enabled column encryption, ignoring any per-command override. Used by
    /// paths that have no per-command setting (bulk copy, prepared statements).
    pub(super) fn column_encryption_enabled_on_connection(&self) -> bool {
        use crate::connection::client_context::ColumnEncryptionSetting;

        self.negotiated_settings.is_column_encryption_supported()
            && self
                .recovery_context
                .client_context
                .as_ref()
                .map(|c| c.column_encryption_setting == ColumnEncryptionSetting::Enabled)
                .unwrap_or(false)
    }

    /// Returns `true` when bulk copy row values should be encrypted: the server
    /// acknowledged Always Encrypted during login and the connection enabled
    /// column encryption. Bulk copy has no per-command override, so this folds
    /// directly against the connection setting.
    pub(super) fn should_encrypt_bulk_copy(&self) -> bool {
        self.column_encryption_enabled_on_connection()
    }

    /// Normalizes a parameter name for matching across
    /// `sp_describe_parameter_encryption` output and RETURNVALUE tokens: strips a
    /// single leading `@` and ASCII-uppercases it, mirroring T-SQL's
    /// case-insensitive identifier matching.
    pub(super) fn normalize_param_name(name: &str) -> String {
        name.strip_prefix('@').unwrap_or(name).to_ascii_uppercase()
    }

    /// Gives an output parameter the server returned unnamed the name it was
    /// sent with. The parser copies the wire name into both fields.
    pub(super) fn restore_output_param_name(
        &self,
        token: &mut crate::token::tokens::ReturnValueToken,
    ) {
        if token.param_name.is_empty()
            && let Some((_, name)) = self
                .output_names_by_ordinal
                .iter()
                .find(|(ordinal, _)| *ordinal == token.param_ordinal)
        {
            token.param_name = name.to_string();
            token
                .column_metadata
                .column_name
                .clone_from(&token.param_name);
        }
    }

    /// Converts a RETURNVALUE token into a [`ReturnValue`], decrypting the value
    /// when it is an encrypted Always Encrypted output parameter and result
    /// decryption is active for the current command.
    ///
    /// An encrypted output parameter arrives as ciphertext with `CryptoMetaData`
    /// but no CEK table; its CEK is the one resolved when the matching input
    /// parameter was encrypted (retained in `output_param_ceks`). Decryption only
    /// happens when the command's effective Column Encryption setting is
    /// `Enabled` — under a `Disabled` or `ResultSetOnly` setting the ciphertext is
    /// passed through unchanged, mirroring the result-column path and ensuring a
    /// stale CEK from an earlier command is never consulted. A plaintext parameter
    /// is returned unchanged. Returns an error if an encrypted output parameter
    /// has no retained CEK or did not arrive as varbinary ciphertext, rather than
    /// surfacing ciphertext to the caller.
    pub(super) fn finalize_return_value(
        &self,
        mut token: crate::token::tokens::ReturnValueToken,
    ) -> TdsResult<ReturnValue> {
        self.restore_output_param_name(&mut token);
        // Only decrypt when the encrypted value carries crypto metadata and
        // result decryption is enabled for this command. Otherwise pass the value
        // through unchanged (plaintext, or ciphertext varbinary when encryption is
        // disabled), consistent with how encrypted result columns are decoded.
        let crypto = match token.column_metadata.crypto_metadata.as_ref() {
            Some(crypto)
                if !self.discarding_response
                    && self.effective_command_ce_setting()
                        == ExecutionColumnEncryptionSetting::Enabled =>
            {
                crypto
            }
            _ => return Ok(token.into()),
        };

        let cek = self
            .output_param_ceks
            .get(&Self::normalize_param_name(&token.param_name))
            .ok_or_else(|| {
                crate::error::Error::ColumnEncryptionError(format!(
                    "No column encryption key available to decrypt encrypted output parameter {}",
                    token.param_name
                ))
            })?;

        let decrypted = match &token.value {
            ColumnValues::Null => ColumnValues::Null,
            ColumnValues::Bytes(cipher) => {
                crate::security::encryption::decrypt_cell(crypto, cek.as_slice(), cipher)?
            }
            other => {
                return Err(crate::error::Error::ColumnEncryptionError(format!(
                    "Encrypted output parameter {} was expected to arrive as varbinary cipher \
                     bytes, but decoded as {other:?}",
                    token.param_name
                )));
            }
        };

        // Reuse the `From<ReturnValueToken>` conversion for the field mapping and
        // only override the decrypted value, so this stays in sync if
        // `ReturnValue` gains fields later.
        let mut return_value: ReturnValue = token.into();
        return_value.value = decrypted;
        Ok(return_value)
    }

    /// Resolves the effective Column Encryption setting for the current command,
    /// folding the per-command override against the connection setting.
    ///
    /// A command's [`ExecutionColumnEncryptionSetting::UseConnectionSetting`]
    /// maps to `Enabled` when the connection enabled Always Encrypted, otherwise
    /// `Disabled`. Explicit per-command values are returned as-is.
    pub(super) fn effective_command_ce_setting(&self) -> ExecutionColumnEncryptionSetting {
        use crate::connection::client_context::ColumnEncryptionSetting;

        match self.current_command_ce_setting {
            ExecutionColumnEncryptionSetting::UseConnectionSetting => {
                let connection_enabled = self
                    .recovery_context
                    .client_context
                    .as_ref()
                    .map(|c| c.column_encryption_setting == ColumnEncryptionSetting::Enabled)
                    .unwrap_or(false);
                if connection_enabled {
                    ExecutionColumnEncryptionSetting::Enabled
                } else {
                    ExecutionColumnEncryptionSetting::Disabled
                }
            }
            other => other,
        }
    }

    /// Calls `sp_describe_parameter_encryption` for the given statement and
    /// parameter declaration, parsing the two result sets into a
    /// [`DescribeParameterEncryptionResult`](crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult).
    ///
    /// The first result set carries the CEK table (keyed by ordinal); the second
    /// describes, per parameter, whether and how it must be encrypted.
    pub(super) async fn describe_parameter_encryption(
        &mut self,
        tsql: &str,
        params_decl: &str,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult>
    {
        use crate::security::describe_parameter_encryption::{
            DescribeParameterEncryptionResult, accumulate_cek_entry, parse_parameter_info,
        };

        // Count every actual describe round-trip so callers/tests can confirm the
        // query-metadata cache is eliding repeats.
        self.describe_round_trips = self.describe_round_trips.saturating_add(1);

        self.transport.reset_reader();
        let database_collation = self.negotiated_settings.database_collation;

        let tsql_param = RpcParameter::new(
            Some("@tsql".into()),
            StatusFlags::NONE,
            SqlType::NVarcharMax(Some(SqlString::from_utf8_string(tsql.to_string()))),
        );
        let params_param = RpcParameter::new(
            Some("@params".into()),
            StatusFlags::NONE,
            SqlType::NVarcharMax(Some(SqlString::from_utf8_string(params_decl.to_string()))),
        );

        let rpc = SqlRpc::new(
            RpcType::Named("sp_describe_parameter_encryption".to_string()),
            None,
            Some(vec![tsql_param, params_param]),
            &database_collation,
            &self.execution_context,
        );
        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        let serialize_result = rpc.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        drop(rpc);
        self.finish_send(serialize_result, message).await?;

        let mut result = DescribeParameterEncryptionResult::new();

        // Result set 1: CEK table metadata.
        match self.next_rowset().await? {
            Some(metadata) => {
                self.current_metadata = Some(metadata);
                self.execution_context.set_has_open_batch(true);
                self.current_result_set_has_been_read_till_end = false;
            }
            None => {
                self.execution_context.set_has_open_batch(false);
                self.current_metadata = None;
                self.current_result_set_has_been_read_till_end = true;
                return Err(crate::error::Error::ColumnEncryptionError(
                    "sp_describe_parameter_encryption returned no result sets".to_string(),
                ));
            }
        }
        while let Some(row) = self.get_next_row().await? {
            accumulate_cek_entry(&mut result.cek_entries, &row)?;
        }

        // Result set 2: per-parameter encryption info.
        if self.advance_to_rows().await? {
            while let Some(row) = self.get_next_row().await? {
                result.parameters.push(parse_parameter_info(&row)?);
            }
        }

        self.close_query().await?;
        Ok(result)
    }

    /// Encrypts, in place, the parameters that `sp_describe_parameter_encryption`
    /// reports as requiring encryption: each flagged parameter's CEK is unwrapped
    /// through the registered key store providers, its plaintext value is
    /// normalized and encrypted, and the resulting ciphertext plus cipher
    /// metadata are stored on the [`RpcParameter`] for serialization.
    ///
    /// The describe result is served from (and populated into) the connection's
    /// query-metadata cache, so repeat executions of the same statement avoid the
    /// extra round-trip.
    pub(super) async fn encrypt_parameters(
        &mut self,
        sql: &str,
        params_decl: &str,
        named_params: &mut [RpcParameter],
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<
        Arc<crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult>,
    > {
        let mut param_refs: Vec<&mut RpcParameter> = named_params.iter_mut().collect();
        self.encrypt_combined_parameters(
            sql,
            params_decl,
            &mut param_refs,
            timeout_sec,
            cancel_handle,
        )
        .await
    }

    /// Describes and encrypts, in place, a combined set of parameter references.
    ///
    /// This is the shared core behind [`encrypt_parameters`](Self::encrypt_parameters)
    /// (all-named) and the stored-procedure path (positional and/or named): the
    /// caller assembles one slice of mutable parameter references in the same
    /// order they were declared in `params_decl`, and
    /// [`apply_parameter_encryption`](Self::apply_parameter_encryption) matches
    /// each describe entry back by name (named) or ordinal (positional).
    pub(super) async fn encrypt_combined_parameters(
        &mut self,
        sql: &str,
        params_decl: &str,
        params: &mut [&mut RpcParameter],
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<
        Arc<crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult>,
    > {
        // Mirror SqlClient: don't cache metadata for statements with output
        // parameters — the client can't validate cached describe results against
        // a RETURNVALUE — but still use it for this call.
        let has_output = params.iter().any(|p| p.is_output());
        let describe = self
            .describe_parameters_cached(sql, params_decl, has_output, timeout_sec, cancel_handle)
            .await?;

        let (providers, cek_cache, trusted_key_paths) = self.cloned_ce_key_material()?;
        let database_collation = self.negotiated_settings.database_collation;
        Self::apply_parameter_encryption(
            &describe,
            &providers,
            &cek_cache,
            params,
            &mut self.output_param_ceks,
            &trusted_key_paths,
            &database_collation,
        )
        .await?;
        Ok(describe)
    }

    /// Returns the describe result for a statement, serving it from the
    /// connection's query-metadata cache when present and otherwise calling
    /// `sp_describe_parameter_encryption` and caching the result.
    ///
    /// When `skip_cache` is set (a statement with output parameters), the fresh
    /// describe result is returned but not stored, matching SqlClient.
    pub(super) async fn describe_parameters_cached(
        &mut self,
        sql: &str,
        params_decl: &str,
        skip_cache: bool,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<
        std::sync::Arc<
            crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult,
        >,
    > {
        use crate::security::query_metadata_cache::QueryMetadataCache;

        let key = QueryMetadataCache::key(&self.negotiated_settings.database, sql);
        if let Some(describe) = self.query_metadata_cache.get(&key) {
            return Ok(describe);
        }

        let describe = std::sync::Arc::new(
            self.describe_parameter_encryption(sql, params_decl, timeout_sec, cancel_handle)
                .await?,
        );
        if !skip_cache {
            self.query_metadata_cache
                .insert(key, std::sync::Arc::clone(&describe));
        }
        Ok(describe)
    }
}
