// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

impl TdsClient {
    /// Abandons an outstanding response, including a partially read row or PLP
    /// value, and waits for ATTENTION acknowledgement before permitting reuse.
    /// `timeout_secs` bounds cancellation settlement, not the original query.
    /// Zero uses the transport's default settlement timeout.
    pub async fn cancel_query(&mut self, timeout_secs: u32) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call.cancel_query_impl(timeout_secs).await;
        call.complete(result)
    }

    pub(super) async fn cancel_query_impl(&mut self, timeout_secs: u32) -> TdsResult<()> {
        if !self.has_open_batch() {
            return Ok(());
        }
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(timeout_secs);
        self.cancel_handle = Some(cancel.child_handle());
        cancel.cancel();
        match self.close_query_impl().await {
            Err(crate::error::Error::OperationCancelledError(_))
                if !self.transport.connection_known_dead() =>
            {
                Ok(())
            }
            result => result,
        }
    }

    /// Abandons an outstanding response the way an ODBC statement close does.
    ///
    /// Unlike [`close_query`](Self::close_query), the unread tail is discarded,
    /// not reported: its rows, messages, statement errors, and parameter-set
    /// completions never reach the caller, and messages captured before this
    /// call are kept. If the response's final packet has already arrived the
    /// server has no work left, so the buffered tail is parsed locally without
    /// a round trip. Otherwise ATTENTION stops the remaining work, as in
    /// [`cancel_query`](Self::cancel_query); `timeout_secs` bounds that
    /// settlement.
    pub async fn abandon_query(&mut self, timeout_secs: u32) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call.abandon_query_impl(timeout_secs).await;
        call.complete(result)
    }

    pub(super) async fn abandon_query_impl(&mut self, timeout_secs: u32) -> TdsResult<()> {
        let reported = self.info_messages.len();
        self.discarding_response = true;
        let result = if !self.has_open_batch() || self.transport.response_fully_received() {
            self.close_query_impl().await
        } else {
            self.cancel_query_impl(timeout_secs).await
        };
        self.discarding_response = false;
        self.info_messages.truncate(reported);
        self.prepared_batch = None;
        match result {
            // A statement error leaves the reader synchronized after the drain.
            Err(crate::error::Error::SqlServerError { .. })
                if !self.transport.connection_known_dead() =>
            {
                Ok(())
            }
            result => result,
        }
    }

    /// Drains all remaining result sets and resets the client for the next request.
    ///
    /// Any unread rows and result sets are consumed so the TDS stream is left in
    /// a clean state. Must be called (or the result sets fully iterated) before
    /// executing another query on the same connection.
    ///
    /// Under [`BatchErrorMode::Continue`] a statement error met while draining
    /// does not stop the drain: the rest of the batch is still consumed, and the
    /// errors that were skipped are returned together as one
    /// [`SqlServerError`](crate::error::Error::SqlServerError) once it is done.
    /// Like one failed statement's errors, at most 1,000 of them and 8 MiB of
    /// their text are kept; any past that are logged as dropped.
    ///
    /// If the drain itself fails, the client state is reset regardless and the
    /// connection is retired: a drain that stops partway leaves the reader at an
    /// unknown offset in the response, and a TDS stream cannot be
    /// resynchronized from there. The error is returned to the caller and
    /// pooled consumers discard the connection rather than reusing it. On a
    /// direct `TdsClient`, the next request after a stream desynchronization
    /// fails with [`ConnectionClosed`](crate::error::Error::ConnectionClosed)
    /// before anything is sent, because session recovery is disabled. On a
    /// non-MARS connection, transport loss (I/O, TLS, or connection closed)
    /// leaves recovery enabled, so an eligible next request may reconnect.
    /// MARS recovery requires an eligible idle failure: no active requests,
    /// open transaction, or in-flight reset. Transport failure during active
    /// work, failed session settlement, or abandonment of an unfinished request
    /// that ran inside or changed the shared transaction retires the physical
    /// connection permanently because safe reuse cannot be established.
    /// Dropping remaining requests does not restore recovery; discard the
    /// connection and establish a new one. See the
    /// [MARS lifecycle design](https://github.com/microsoft/mssql-rs/blob/main/docs/mars-design.md).
    #[instrument(skip(self), level = "info")]
    pub async fn close_query(&mut self) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call.close_query_impl().await;
        call.complete(result)
    }

    pub(super) async fn close_query_impl(&mut self) -> TdsResult<()> {
        self.interrupted_read_settled = false;
        if !self.has_open_batch() {
            // The request is over even when the walk already reached its end.
            self.reset_statement_walk_state();
            self.commit_mars_batch_env_if_dirty();
            self.release_mars_primary_session_if_clean();
            return Ok(());
        }
        // Statement errors skipped under `Continue`; see below. Only the errors
        // are carried: every `SqlServerError` reaching this drain is built by
        // `Error::from_sql_errors` (statement_error_keeping_batch_open,
        // handle_row_done, the draining ERROR arm), which attaches no info
        // messages, so there are none to drop. Server messages reach the caller
        // through `take_info_messages()` instead.
        let mut skipped = SkippedErrors::default();
        // call next row to consume any remaining tokens
        let drain_result = loop {
            match self.advance_to_rows_impl().await {
                Ok(true) => continue,
                Ok(false) => break Ok(()),
                // Under `Continue` a statement error leaves the batch open with
                // the reader just past it. Stopping here would clear the batch
                // over unread tokens and desynchronize the next command.
                Err(crate::error::Error::SqlServerError { diagnostics })
                    if self.has_open_batch() =>
                {
                    skipped.keep(diagnostics.errors);
                }
                Err(error) => break Err(error),
            }
        };
        let drain_result = match drain_result {
            Ok(()) if skipped.errors.is_empty() => Ok(()),
            Ok(()) => Err(skipped.into_error()),
            Err(crate::error::Error::SqlServerError { diagnostics }) => {
                skipped.keep(diagnostics.errors);
                Err(skipped.into_error())
            }
            Err(error) => {
                // The failure that stopped the drain is returned, because it
                // decides whether the connection is retired. The statement errors
                // skipped before it cannot ride on that error type, so at least
                // make their loss visible.
                if !skipped.errors.is_empty() {
                    warn!(
                        count = skipped.errors.len() + skipped.dropped,
                        "Discarding statement errors skipped during the close_query drain"
                    );
                }
                Err(error)
            }
        };
        if drain_result.is_ok() {
            info!("No more rows to consume.");
        }
        // Reset the current metadata, return values, and timeout/cancel state.
        // Note: `info_messages` is intentionally NOT cleared here. Draining the
        // trailing token stream above can surface INFO/warning messages (e.g. a
        // PRINT after the last result set), and the caller drains them via
        // `take_info_messages()` after this returns (see the ODBC
        // `abandon_and_release` path). Clearing them here would discard them.
        // The sp_prepexec @handle, if any, was captured during the drain above
        // (see push_return_value) and survives this clear.
        self.current_metadata = None;
        self.current_result_ended_with_done_in_proc = false;
        self.clear_return_values();
        self.abort_pending_prepare_capture();
        self.remaining_request_timeout = None;
        self.cancel_handle = None;
        self.active_row_read_state = ActiveRowReadState::Idle;
        self.row_already_positioned = false;
        self.parked_token = None;
        self.reset_statement_walk_state();
        self.current_command_ce_setting = ExecutionColumnEncryptionSetting::UseConnectionSetting;
        self.execution_context.set_has_open_batch(false);

        if let Err(error) = drain_result {
            self.abort_mars_batch_env_if_dirty();
            // A drain that stops partway retires the connection (see the doc
            // comment). A server-reported error is different: the batch ran and
            // failed, and the reader is still on a token boundary, so retiring
            // would poison a healthy pooled connection every time a batch ends in
            // RAISERROR.
            //
            // `SqlServerError` alone does not prove the stream is intact: the
            // ERROR-token handlers build one even when their own drain fails.
            // Those arms call `retire_after_failed_drain` themselves, so by the
            // time such an error reaches here the transport is already marked
            // dead and this exemption cannot revive it.
            //
            // The state above is still cleared first: leaving the batch open
            // would mask this error behind `ALREADY_EXECUTING_ERROR` on every
            // later call, which made the original failure look like a permanent
            // wedge.
            if !matches!(error, crate::error::Error::SqlServerError { .. }) {
                self.retire_after_failed_drain(&error);
            }
            self.release_mars_primary_session_if_clean();
            return Err(error);
        }
        self.commit_mars_batch_env_if_dirty();
        self.release_mars_primary_session_if_clean();
        Ok(())
    }

    /// Close the underlying transport, ending the TDS session.
    #[instrument(skip(self), level = "info")]
    pub async fn close_connection(&mut self) -> TdsResult<()> {
        // An intentional close is not a recoverable disconnect: disable recovery
        // so a later call on a lingering handle cannot silently resurrect it.
        self.recovery_context.session_recovery_negotiated = false;
        if let Some(mars) = self.mars.clone() {
            let is_primary = self
                .mars_state
                .as_ref()
                .is_some_and(|s| !s.is_child_session);
            if is_primary {
                self.release_mars_primary_session_if_clean();
                if let Some(state) = self.mars_state.as_mut() {
                    state.primary_reset_guard = None;
                    state.primary_token = None;
                }
                // Marked dead only once the connection is closed (or this future
                // is cancelled): a session marked dead while its request may still
                // run retires the connection, which would turn this graceful close
                // into an abort.
                struct MarkDeadOnExit<'a>(&'a mut AnyTransport);
                impl Drop for MarkDeadOnExit<'_> {
                    fn drop(&mut self) {
                        self.0.mark_known_dead();
                    }
                }
                let _mark_dead = MarkDeadOnExit(&mut self.transport);
                return mars.close_graceful().await;
            }
        }
        self.transport.mark_known_dead();
        self.transport.close_transport().await?;
        Ok(())
    }

    /// Sends ATTENTION and attempts to drain the active response through DONE_ATTN.
    ///
    /// This method:
    /// 1. Send MT_ATTN (0x06) packet to cancel the current operation
    /// 2. Drain unread row and control tokens using the current parser metadata
    /// 3. Apply state-bearing control tokens and clear the cancelled result
    /// 4. Stop at a DONE token with the ATTN (0x0020) status flag
    ///
    /// Draining is required before reuse because ATTENTION is asynchronous; a
    /// later command would otherwise consume bytes from the cancelled response.
    ///
    /// A MARS primary between commands holds no session and has no request to
    /// cancel, so it sends nothing and returns `Ok(true)`, as an idle connection's
    /// server acknowledges one.
    ///
    /// # Arguments
    ///
    /// * `timeout` - Maximum time for sending ATTENTION and draining through its
    ///   acknowledgement
    ///
    /// # Returns
    ///
    /// * `Ok(true)` - Attention acknowledged by server
    /// * `Ok(false)` - Attention sent but timeout expired waiting for ACK
    /// * `Err(_)` - Error sending attention or reading response
    #[instrument(skip(self), level = "info")]
    pub async fn send_attention_with_timeout(&mut self, timeout: Duration) -> TdsResult<bool> {
        let mut call = self.primary_read()?;
        let result = call.send_attention_with_timeout_impl(timeout).await;
        call.complete(result)
    }

    pub(super) async fn send_attention_with_timeout_impl(
        &mut self,
        timeout: Duration,
    ) -> TdsResult<bool> {
        self.interrupted_read_settled = false;
        if self.mars_primary_idle() && !self.is_connection_dead() {
            self.normalize_after_attention();
            return Ok(true);
        }
        let parser_context = match self.current_metadata.as_ref() {
            Some(metadata) => ParserContext::ColumnMetadata(Arc::clone(metadata), None),
            None => ParserContext::ColumnEncryption(
                self.negotiated_settings.is_column_encryption_supported(),
            ),
        };
        let result = self
            .transport
            .send_attention_with_timeout(&parser_context, timeout)
            .await;
        self.consume_attention_settlement();
        self.normalize_after_attention();
        // MS-TDS 2.2.1.7, 2.2.7.6: the acknowledgement, a DONE with DONE_ATTN,
        // ends the cancelled response.
        if matches!(result, Ok(true)) {
            self.release_mars_primary_session_if_clean();
        }
        result
    }
}
