// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

impl TdsClient {
    /// Check if the connection has an active transaction.
    ///
    /// A transaction is considered active when a BEGIN TRANSACTION has been
    /// executed and no corresponding COMMIT or ROLLBACK has occurred.
    ///
    /// # Returns
    ///
    /// * `true` - if a transaction is active on this connection
    /// * `false` - if no transaction is active (autocommit mode)
    pub fn has_active_transaction(&self) -> bool {
        self.execution_context.has_active_transaction()
    }

    /// Returns whether session recovery (idle connection resiliency) was
    /// negotiated at login and has not been permanently disabled by the client.
    ///
    /// When `true`, the driver will transparently attempt to reconnect and
    /// restore session state if a dead connection is detected before executing
    /// a command — provided the session is in a recoverable state (no open
    /// transactions, etc.).
    pub fn is_session_recovery_enabled(&self) -> bool {
        self.recovery_context.session_recovery_negotiated
            && !self.recovery_context.validation_failed
    }

    /// Test only.
    /// Returns the number of times this connection has been successfully
    /// recovered after detecting a dead connection.
    ///
    /// The count is incremented each time [`reconnect()`] completes
    /// successfully, including session-state restoration and server-property
    /// validation.
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn connection_recovery_count(&self) -> u32 {
        self.recovery_context.recovery_count
    }

    /// Begin a new transaction with the given isolation level and optional name.
    ///
    /// Fails if a batch is currently executing. Use [`has_active_transaction`](Self::has_active_transaction)
    /// to check whether a transaction is already open. Runs unbounded — see
    /// [`begin_transaction_with_options`](Self::begin_transaction_with_options)
    /// to bound the wait (e.g. with a statement's `SQL_ATTR_QUERY_TIMEOUT`).
    /// Names longer than 32 UTF-16 code units are rejected before starting a command.
    #[instrument(skip(self), level = "info")]
    pub async fn begin_transaction(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
    ) -> TdsResult<()> {
        self.begin_transaction_with_options(isolation_level, name, ())
            .await
    }

    /// Like [`begin_transaction`](Self::begin_transaction), but honors
    /// `options` — in particular its timeout, so an implicit transaction begin
    /// (e.g. the autocommit-off prologue a driver runs before every statement)
    /// cannot wait past a caller-supplied deadline. Mirrors msodbcsql's
    /// `CheckOptions`, which passes `GetQueryTimeOut(lpstmt)` to
    /// `ExecTMRImmediate` (`sqlccmd.cpp:10572-10586`).
    /// Names longer than 32 UTF-16 code units are rejected before starting a command.
    #[instrument(skip(self, options), level = "info")]
    pub async fn begin_transaction_with_options<'a>(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        if self.command_is_busy() {
            return Err(UsageError(
                "Cannot begin transaction while another batch is executing.".to_string(),
            ));
        }
        self.execute_transaction_request(
            TransactionManagementType::Begin(CreateTxnParams {
                level: isolation_level,
                name,
            }),
            options.into(),
            None,
        )
        .await
    }

    /// Create a savepoint within the current transaction.
    ///
    /// The savepoint `name` can later be passed to
    /// [`rollback_transaction`](Self::rollback_transaction) to partially undo work.
    /// The name must be nonempty and at most 32 UTF-16 code units.
    #[instrument(skip(self), level = "info")]
    pub async fn save_transaction(&mut self, name: String) -> TdsResult<()> {
        if self.command_is_busy() {
            return Err(UsageError(
                "Cannot save transaction while another batch is executing.".to_string(),
            ));
        }
        let params = TransactionManagementType::Save(name);
        params.payload_lengths()?;
        self.begin_command();
        let transaction = TransactionManagementRequest::new(params, &self.execution_context);
        let mut packet_writer =
            transaction.create_packet_writer(self.transport.as_writer(), None, None);
        transaction.serialize(&mut packet_writer).await?;

        self.consume_transaction_response().await?;

        Ok(())
    }

    /// Commit the current transaction.
    ///
    /// If `create_txn_params` is provided, a new transaction begins immediately
    /// after the commit (atomic commit-and-begin).
    /// Runs unbounded; use [`commit_transaction_with_options`](Self::commit_transaction_with_options)
    /// to supply a timeout or cancellation handle.
    /// Both names must be at most 32 UTF-16 code units.
    #[instrument(skip(self), level = "info")]
    pub async fn commit_transaction(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
    ) -> TdsResult<()> {
        self.commit_transaction_with_options(name, create_txn_params, ())
            .await
    }

    /// Commits with a request timeout and cancellation budget supplied through
    /// `options`. Transaction completion never reconnects onto a new session.
    /// Both names must be at most 32 UTF-16 code units.
    pub async fn commit_transaction_with_options<'a>(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        if self.command_is_busy() {
            return Err(UsageError(
                "Cannot commit transaction while another batch is executing.".to_string(),
            ));
        }
        self.execute_transaction_request(
            TransactionManagementType::Commit {
                name,
                create_txn_params,
            },
            options.into(),
            None,
        )
        .await
    }

    /// Roll back the current transaction, or roll back to a named savepoint.
    ///
    /// If `create_txn_params` is provided, a new transaction begins immediately
    /// after the rollback.
    /// Runs unbounded; use [`rollback_transaction_with_options`](Self::rollback_transaction_with_options)
    /// to supply a timeout or cancellation handle.
    /// Use `None` for an unnamed full rollback; an explicit empty `name` is rejected.
    /// Both names must be at most 32 UTF-16 code units.
    #[instrument(skip(self), level = "info")]
    pub async fn rollback_transaction(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
    ) -> TdsResult<()> {
        self.rollback_transaction_with_options(name, create_txn_params, ())
            .await
    }

    /// Rolls back with a request timeout and cancellation budget supplied through
    /// `options`. Transaction completion never reconnects onto a new session.
    /// Use `None` for an unnamed full rollback; an explicit empty `name` is rejected.
    /// Both names must be at most 32 UTF-16 code units.
    pub async fn rollback_transaction_with_options<'a>(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        if self.command_is_busy() {
            return Err(UsageError(
                "Cannot rollback transaction while another batch is executing.".to_string(),
            ));
        }
        self.execute_transaction_request(
            TransactionManagementType::Rollback {
                name,
                create_txn_params,
            },
            options.into(),
            None,
        )
        .await
    }

    pub(in crate::connection) async fn execute_transaction_request(
        &mut self,
        transaction_params: TransactionManagementType,
        options: ExecuteOptions<'_>,
        operation_deadline: Option<Instant>,
    ) -> TdsResult<()> {
        if self.command_is_busy() {
            return Err(UsageError(
                "Cannot execute a transaction request while another batch is executing."
                    .to_string(),
            ));
        }
        transaction_params.payload_lengths()?;
        Self::operation_time_remaining(operation_deadline)?;
        let ExecuteOptions {
            timeout,
            cancel,
            on_error,
            deadline,
            ..
        } = options;
        Self::note_on_error_ignored(on_error);
        let send_deadline = match (operation_deadline, deadline) {
            (Some(operation), Some(send)) => Some(operation.min(send)),
            (operation, send) => operation.or(send),
        };

        self.begin_command();
        let reconnect_elapsed = if matches!(transaction_params, TransactionManagementType::Begin(_))
        {
            self.check_connection(timeout, cancel, true, send_deadline)
                .await?
        } else {
            if self.is_connection_dead() {
                return Err(crate::error::Error::ConnectionClosed(
                    "Cannot complete a transaction on a closed connection".to_string(),
                ));
            }
            Duration::ZERO
        };
        let resolved = Self::deduct_timeout(timeout, reconnect_elapsed).into_timeout()?;
        self.remaining_request_timeout =
            Self::operation_time_remaining(operation_deadline)?.or(resolved.duration());
        self.cancel_handle = cancel.map(|handle| handle.child_handle());
        let prior_conversion_loss = matches!(
            transaction_params,
            TransactionManagementType::Commit { .. } | TransactionManagementType::Rollback { .. }
        )
        .then_some(self.code_page_conversion_loss);

        let result = async {
            let send_started = self.request_timeout_start();
            let transaction =
                TransactionManagementRequest::new(transaction_params, &self.execution_context);
            let mut packet_writer = transaction.create_packet_writer(
                self.transport.as_writer(),
                resolved.seconds(),
                cancel,
            );
            packet_writer.set_operation_deadline(send_deadline);
            let sent = transaction.serialize(&mut packet_writer).await;
            let message = packet_writer.suspend();
            drop(transaction);
            self.finish_send(sent, message).await?;
            if let Some(deadline) = operation_deadline {
                self.remaining_request_timeout = Some(
                    deadline.saturating_duration_since(tokio::time::Instant::now().into_std()),
                );
            } else if let Some(start) = send_started {
                self.update_remaining_timeout(start);
            }
            self.consume_transaction_response().await
        }
        .await;
        // Internal transaction completion must retain the bulk batch's verdict,
        // including when sending or consuming the transaction response fails.
        if let Some(had_loss) = prior_conversion_loss {
            self.code_page_conversion_loss = had_loss;
        }
        self.remaining_request_timeout = None;
        self.cancel_handle = None;
        result
    }

    /// Retrieve the DTC (Distributed Transaction Coordinator) network address from the server.
    ///
    /// Returns a result set that can be iterated with the normal row-reading API.
    #[instrument(skip(self), level = "info")]
    pub async fn get_dtc_address(&mut self) -> TdsResult<()> {
        if self.command_is_busy() {
            return Err(UsageError(
                "Cannot get DTC address while another batch is executing.".to_string(),
            ));
        }
        self.begin_command();
        let transaction = TransactionManagementRequest::new(
            TransactionManagementType::GetDtcAddress,
            &self.execution_context,
        );
        let mut packet_writer =
            transaction.create_packet_writer(self.transport.as_writer(), None, None);
        transaction.serialize(&mut packet_writer).await?;

        // GetDtcAddress returns a result set, unlike other transaction commands
        // Set up execution state for result iteration (similar to execute())
        let metadata = self.next_rowset().await?;
        if metadata.is_none() {
            self.execution_context.set_has_open_batch(false);
            self.current_metadata = None;
        } else {
            self.current_metadata = metadata;
            self.execution_context.set_has_open_batch(true);
        }

        Ok(())
    }

    #[instrument(skip(self), level = "info")]
    pub(crate) async fn consume_transaction_response(&mut self) -> TdsResult<()> {
        // A drop guard cannot hold `&mut self` across the drain, so the flag is
        // the guard: every return below clears it, and a dropped future leaves
        // it for the next request boundary to retire.
        self.transaction_response_pending = true;
        let mut errors = Vec::new();
        let drained = self.drain_transaction_response(&mut errors).await;
        self.transaction_response_pending = false;
        if let Err(error) = drained {
            self.retire_after_failed_drain(&error);
            let connection_retired = self.transport.connection_known_dead();
            if connection_retired {
                // Transaction APIs that send directly may not consult the dead
                // flag before writing. Drop the stream so they cannot consume
                // this failed response's trailing tokens as their own.
                self.transport.abort_transport();
            }
            if errors.is_empty() {
                return Err(error);
            }
            // Same precedence as the drain after a statement error: the server's
            // COMMIT/ROLLBACK failure reason outranks the drain failure, which has
            // already decided how the connection is retired. That includes a
            // timeout or cancellation whose ATTENTION settled: the stream is in
            // sync and the request failed on the server before it was cut short.
            warn!(connection_retired, error = ?error, "Transaction response drain failed after server errors");
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(crate::error::Error::from_sql_errors(errors))
        }
    }

    /// Retires the connection when a transaction-manager response was abandoned
    /// mid-read because its future was dropped. Its remaining tokens are still
    /// unread, so the next request would read them as its own response.
    ///
    /// Called from both request-boundary sites, like
    /// `settle_abandoned_reset_verification`, and idempotent.
    pub(super) fn settle_abandoned_transaction_response(&mut self) {
        if !std::mem::take(&mut self.transaction_response_pending) {
            return;
        }
        warn!("A transaction-manager response was abandoned mid-read; retiring the connection");
        // Drop the stream, not just mark it dead: `save_transaction` and
        // `get_dtc_address` send without consulting the dead flag, and the
        // abandoned response's tokens are still in the socket.
        self.transport.abort_transport();
        self.recovery_context.session_recovery_negotiated = false;
    }

    async fn drain_transaction_response(
        &mut self,
        collected_errors: &mut Vec<SqlErrorInfo>,
    ) -> TdsResult<()> {
        loop {
            let token = self.next_response_token(&ParserContext::None(())).await?;
            // MS-TDS 2.2.7.6-2.2.7.8: DONEINPROC never ends a response, and a
            // DONE or DONEPROC with DONE_MORE or DONE_RPCINBATCH leaves tokens unread.
            let ends_response = match &token {
                Tokens::Done(done) | Tokens::DoneProc(done) => done.ends_response(),
                _ => false,
            };

            match token {
                Tokens::DoneInProc(done) | Tokens::DoneProc(done) | Tokens::Done(done) => {
                    info!("done while consume_transaction_response: {:?}", done);

                    // MS-TDS 2.2.7.6: DONE_SRVERROR is sent in place of DONE_ERROR
                    // for a severe error, so either flag means the request failed.
                    let failed = done
                        .status
                        .intersects(DoneStatus::ERROR | DoneStatus::SERVER_ERROR);
                    if failed && collected_errors.is_empty() {
                        return Err(crate::error::Error::ProtocolError(
                            "Server reported error in DONE token without preceding ERROR token"
                                .to_string(),
                        ));
                    }

                    let count = self.count_map.entry(done.cur_cmd).or_insert(0);
                    // Use saturating_add to prevent integer overflow from malicious/corrupted TDS responses
                    *count = count.saturating_add(done.row_count);

                    if ends_response {
                        info!("No more rows for current command: {:?}", done.cur_cmd);
                        return Ok(());
                    }
                }
                Tokens::Error(error_token) => {
                    info!(?error_token);
                    collected_errors.push(self.record_error_token(&error_token));
                    continue;
                }
                Tokens::Info(info_token) => {
                    info!(?info_token);
                    self.capture_info_message(&info_token);
                    continue;
                }
                Tokens::EnvChange(env_change) => {
                    info!(?env_change);
                    if env_change.sub_type == EnvChangeTokenSubType::ResetConnection {
                        self.on_reset_connection_ack();
                    }
                    self.execution_context
                        .capture_change_property(&env_change, &mut self.negotiated_settings)?;
                    continue;
                }
                Tokens::SessionState(session_state) => {
                    self.recovery_context
                        .process_session_state(&session_state)?;
                    continue;
                }
                _ => {
                    return Err(crate::error::Error::ProtocolError(format!(
                        "Unexpected token while reading transaction request response: {}",
                        Self::token_variant_name(&token)
                    )));
                }
            }
        }
    }
}
