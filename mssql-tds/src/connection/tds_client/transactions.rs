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
        if let Some(mars) = &self.mars {
            mars.current_transaction_descriptor() != 0
        } else {
            self.execution_context.has_active_transaction()
        }
    }

    /// Returns whether session recovery (idle connection resiliency) was
    /// negotiated with the server during login.
    ///
    /// When `true`, the driver will transparently attempt to reconnect and
    /// restore session state if a dead connection is detected before executing
    /// a command — provided the session is in a recoverable state (no open
    /// transactions, etc.).
    pub fn is_session_recovery_enabled(&self) -> bool {
        if let Some(mars) = &self.mars {
            mars.is_session_recovery_enabled()
        } else {
            self.recovery_context.session_recovery_negotiated
        }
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
        if let Some(mars) = &self.mars {
            mars.recovery_count()
        } else {
            self.recovery_context.recovery_count
        }
    }

    /// Begin a new transaction with the given isolation level and optional name.
    ///
    /// Fails if a batch is currently executing. Use [`has_active_transaction`](Self::has_active_transaction)
    /// to check whether a transaction is already open. Runs unbounded — see
    /// [`begin_transaction_with_options`](Self::begin_transaction_with_options)
    /// to bound the wait (e.g. with a statement's `SQL_ATTR_QUERY_TIMEOUT`).
    #[instrument(skip(self), level = "info")]
    pub async fn begin_transaction(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
    ) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call
            .begin_transaction_with_options(isolation_level, name, ())
            .await;
        call.complete(result)
    }

    /// Like [`begin_transaction`](Self::begin_transaction), but honors
    /// `options` — in particular its timeout, so an implicit transaction begin
    /// (e.g. the autocommit-off prologue a driver runs before every statement)
    /// cannot wait past a caller-supplied deadline. Mirrors msodbcsql's
    /// `CheckOptions`, which passes `GetQueryTimeOut(lpstmt)` to
    /// `ExecTMRImmediate` (`sqlccmd.cpp:10572-10586`). It begins one even when
    /// a transaction is active; on a MARS connection, where another session may
    /// begin one at any time, a begin that should happen only without one
    /// belongs in [`begin_transaction_if_none`](Self::begin_transaction_if_none).
    #[instrument(skip(self, options), level = "info")]
    pub async fn begin_transaction_with_options<'a>(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call
            .begin_transaction_with_options_impl(isolation_level, name, options)
            .await;
        call.complete(result)
    }

    pub(super) async fn begin_transaction_with_options_impl<'a>(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        self.start_transaction_request("begin transaction")?;
        self.execute_transaction_request_impl(
            TransactionManagementType::Begin(CreateTxnParams {
                level: isolation_level,
                name,
            }),
            options.into(),
            None,
        )
        .await
    }

    /// Begins a transaction unless one is already active, and reports whether
    /// it began one. On a MARS connection the check is made once this request
    /// holds the lock that serializes transaction requests, so requests on
    /// several sessions doing this at once begin one transaction between them,
    /// where checking [`has_active_transaction`](Self::has_active_transaction)
    /// first and then calling [`begin_transaction`](Self::begin_transaction)
    /// could begin one each.
    #[instrument(skip(self, options), level = "info")]
    pub async fn begin_transaction_if_none<'a>(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<bool> {
        let mut call = self.primary_call()?;
        let result = call
            .begin_transaction_if_none_impl(isolation_level, name, options)
            .await;
        call.complete(result)
    }

    pub(super) async fn begin_transaction_if_none_impl<'a>(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<bool> {
        self.start_transaction_request("begin transaction")?;
        self.send_transaction_request(
            TransactionManagementType::Begin(CreateTxnParams {
                level: isolation_level,
                name,
            }),
            options.into(),
            None,
            true,
        )
        .await
    }

    /// Create a savepoint within the current transaction.
    ///
    /// The savepoint `name` can later be passed to
    /// [`rollback_transaction`](Self::rollback_transaction) to partially undo work.
    #[instrument(skip(self), level = "info")]
    pub async fn save_transaction(&mut self, name: String) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call.save_transaction_impl(name).await;
        call.complete(result)
    }

    pub(super) async fn save_transaction_impl(&mut self, name: String) -> TdsResult<()> {
        self.start_transaction_request("save transaction")?;
        self.execute_transaction_request_impl(
            TransactionManagementType::Save(name),
            ExecuteOptions::default(),
            None,
        )
        .await
    }

    /// Commit the current transaction.
    ///
    /// If `create_txn_params` is provided, a new transaction begins immediately
    /// after the commit (atomic commit-and-begin).
    /// Runs unbounded; use [`commit_transaction_with_options`](Self::commit_transaction_with_options)
    /// to supply a timeout or cancellation handle.
    #[instrument(skip(self), level = "info")]
    pub async fn commit_transaction(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
    ) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call
            .commit_transaction_with_options(name, create_txn_params, ())
            .await;
        call.complete(result)
    }

    /// Commits with a request timeout and cancellation budget supplied through
    /// `options`. Transaction completion never reconnects onto a new session.
    pub async fn commit_transaction_with_options<'a>(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call
            .commit_transaction_with_options_impl(name, create_txn_params, options)
            .await;
        call.complete(result)
    }

    pub(super) async fn commit_transaction_with_options_impl<'a>(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        self.start_transaction_request("commit transaction")?;
        self.execute_transaction_request_impl(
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
    #[instrument(skip(self), level = "info")]
    pub async fn rollback_transaction(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
    ) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call
            .rollback_transaction_with_options(name, create_txn_params, ())
            .await;
        call.complete(result)
    }

    /// Rolls back with a request timeout and cancellation budget supplied through
    /// `options`. Transaction completion never reconnects onto a new session.
    pub async fn rollback_transaction_with_options<'a>(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call
            .rollback_transaction_with_options_impl(name, create_txn_params, options)
            .await;
        call.complete(result)
    }

    pub(super) async fn rollback_transaction_with_options_impl<'a>(
        &mut self,
        name: Option<String>,
        create_txn_params: Option<CreateTxnParams>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        self.start_transaction_request("rollback transaction")?;
        self.execute_transaction_request_impl(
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
        let mut call = self.primary_call()?;
        let result = call
            .execute_transaction_request_impl(transaction_params, options, operation_deadline)
            .await;
        call.complete(result)
    }

    pub(super) async fn execute_transaction_request_impl(
        &mut self,
        transaction_params: TransactionManagementType,
        options: ExecuteOptions<'_>,
        operation_deadline: Option<Instant>,
    ) -> TdsResult<()> {
        self.send_transaction_request(transaction_params, options, operation_deadline, false)
            .await
            .map(|_| ())
    }

    /// Refuses a transaction request while a command runs, naming it as
    /// `operation`. Clears
    /// [`last_transaction_request_began`](Self::last_transaction_request_began)
    /// first, so a refused call does not report an earlier call's transaction.
    fn start_transaction_request(&mut self, operation: &str) -> TdsResult<()> {
        self.last_transaction_request_began = false;
        if self.command_is_busy() {
            return Err(UsageError(format!(
                "Cannot {operation} while another batch is executing."
            )));
        }
        Ok(())
    }

    /// Sends a transaction manager request. With `unless_active`, nothing is
    /// sent and `false` returned if a transaction is active, judged where the
    /// request is serialized against other transaction requests.
    async fn send_transaction_request(
        &mut self,
        transaction_params: TransactionManagementType,
        options: ExecuteOptions<'_>,
        operation_deadline: Option<Instant>,
        unless_active: bool,
    ) -> TdsResult<bool> {
        self.start_transaction_request("execute a transaction request")?;
        Self::bulk_copy_time_remaining(operation_deadline)?;
        if let Some(mars) = self.mars.as_ref() {
            mars.check_internal_transaction(self.internal_txn_owner())?;
        }
        let ExecuteOptions {
            timeout,
            cancel,
            on_error,
            ..
        } = options;
        Self::note_on_error_ignored(on_error);

        // On a primary MARS client, serialize transaction requests through
        // `MarsConnection::send_shared_transaction_request` so `txn_barrier`
        // (write lock) and the 10-session SMP cache coordinate with concurrent
        // `TdsRequest` handles.
        if let Some(mars) = self.mars.clone() {
            let is_primary = self
                .mars_state
                .as_ref()
                .is_some_and(|s| !s.is_child_session);
            if is_primary {
                // The primary keeps a finished command's session until its next
                // command, and this request runs on a session of its own: hand
                // the session over first, so a response end the server still
                // owes on it is settled, and waited for, like a request's.
                self.release_mars_primary_session_if_clean();
                let mars_opts = ExecuteOptions {
                    timeout,
                    cancel,
                    ..Default::default()
                };
                let outcome = Box::pin(mars.send_shared_transaction_request(
                    transaction_params,
                    mars_opts,
                    self.internal_txn_owner(),
                    None,
                    unless_active,
                    operation_deadline,
                ))
                .await;
                self.last_transaction_request_began = outcome.began_transaction;
                // A request sent here is this client's new command, as without
                // MARS, where `execute_transaction_request_raw` begins one: the
                // last command's results go, and the response's messages replace
                // its messages. Nothing was sent for `Ok(false)`.
                if !matches!(outcome.result, Ok(false)) {
                    self.begin_command();
                    self.info_messages = outcome.info_messages;
                }
                self.execution_context
                    .set_transaction_descriptor(mars.current_transaction_descriptor());
                mars.sync_negotiated_and_env(&mut self.negotiated_settings);
                return outcome.result;
            }
            // Child MARS session (e.g. `MarsSessionLease` in `mssql-odbc`):
            // serialize against concurrent statement sends via `txn_barrier` write
            // lock, once other sessions' settlements are done. One deadline covers
            // that wait, the lock and the request.
            let deadline = crate::connection::mars::earliest_deadline(
                operation_deadline.map(tokio::time::Instant::from_std),
                crate::connection::mars::command_deadline(timeout),
            );
            let _txn_write_guard = mars.lock_txn_barrier_settled(deadline, cancel).await?;
            self.execution_context
                .set_transaction_descriptor(mars.current_transaction_descriptor());
            let active = self.execution_context.has_active_transaction();
            if unless_active && active {
                return Ok(false);
            }
            let begin = matches!(transaction_params, TransactionManagementType::Begin(_));
            // A future dropped between the send and the response's end leaves a
            // change to the connection-wide transaction unseen, which the
            // dropped session's settlement cannot tell: retire the connection,
            // as the shared path does.
            let mut in_flight = crate::connection::mars::TmRequestInFlight {
                mars: &mars,
                armed: true,
            };
            if let Some(state) = self.mars_state.as_mut() {
                state.in_tm_request = true;
            }
            let (res, send_attempted) = self
                .execute_transaction_request_raw(
                    transaction_params,
                    timeout,
                    cancel,
                    deadline.map(tokio::time::Instant::into_std),
                )
                .await;
            if let Some(state) = self.mars_state.as_mut() {
                state.in_tm_request = false;
            }
            let confirmed_or_unsent = match &res {
                Ok(()) | Err(crate::error::Error::SqlServerError { .. }) => true,
                Err(_) if !send_attempted => true,
                Err(error) => self.take_settled_drain_interruption(error),
            };
            if confirmed_or_unsent {
                in_flight.armed = false;
            } else {
                self.transport.mark_known_dead();
            }
            // Drop `in_flight` while `_txn_write_guard` is still held so an
            // unconfirmed transaction outcome retires the connection before any
            // sibling can stamp or start a transaction.
            drop(in_flight);
            // The response's final DONE can still be followed by the packet
            // that ends its message, and this session stays with its owner.
            // Read it while the transaction lock is held, so the next
            // transaction request cannot reach the server while this one
            // still counts as pending (spec-ambiguities.md, MS-TDS 2.2.5.3.2).
            // As in a settlement, the outcome stands and a failure retires the
            // connection: this session could not be settled.
            if matches!(
                res,
                Ok(()) | Err(crate::error::Error::SqlServerError { .. })
            ) && let Some(net) = self.transport.as_network_mut()
                && let Err(error) = net.read_response_tail().await
            {
                warn!(
                    %error,
                    "MARS transaction response's final packet was not read; retiring physical connection"
                );
                mars.mark_unrecoverable();
            }
            // Judged under the lock, so no other transaction request ran since.
            self.last_transaction_request_began =
                begin && !active && mars.current_transaction_descriptor() != 0;
            return res.map(|()| true);
        }

        let active = self.execution_context.has_active_transaction();
        if unless_active && active {
            return Ok(false);
        }
        let begin = matches!(transaction_params, TransactionManagementType::Begin(_));
        let (res, _) = self
            .execute_transaction_request_raw(
                transaction_params,
                timeout,
                cancel,
                operation_deadline,
            )
            .await;
        self.last_transaction_request_began =
            begin && !active && self.execution_context.has_active_transaction();
        res.map(|()| true)
    }

    /// Sends a TDS Transaction Manager request and consumes its response.
    ///
    /// Returns `(result, send_attempted)`: `send_attempted == false` proves no
    /// packet of this request was committed to the transport (pre-send check,
    /// timeout, cancellation, or serialization validation failed first).
    pub(super) async fn execute_transaction_request_raw(
        &mut self,
        transaction_params: TransactionManagementType,
        timeout: Option<u32>,
        cancel: Option<&CancelHandle>,
        operation_deadline: Option<Instant>,
    ) -> (TdsResult<()>, bool) {
        let mut send_attempted = false;
        let result = async {
            self.begin_command();
            let reconnect_elapsed =
                if matches!(transaction_params, TransactionManagementType::Begin(_)) {
                    self.check_connection(timeout, cancel, true, operation_deadline)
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
                Self::bulk_copy_time_remaining(operation_deadline)?.or(resolved.duration());
            self.cancel_handle = cancel.map(|handle| handle.child_handle());
            let prior_conversion_loss = matches!(
                transaction_params,
                TransactionManagementType::Commit { .. }
                    | TransactionManagementType::Rollback { .. }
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
                packet_writer.set_operation_deadline(operation_deadline);
                let sent = transaction.serialize(&mut packet_writer).await;
                let message = packet_writer.suspend();
                send_attempted = message.send_attempted();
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
        .await;
        (result, send_attempted)
    }

    /// Retrieve the DTC (Distributed Transaction Coordinator) network address from the server.
    ///
    /// Returns a result set that can be iterated with the normal row-reading API.
    #[instrument(skip(self), level = "info")]
    pub async fn get_dtc_address(&mut self) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call.get_dtc_address_impl().await;
        call.complete(result)
    }

    pub(super) async fn get_dtc_address_impl(&mut self) -> TdsResult<()> {
        if self.command_is_busy() {
            return Err(UsageError(
                "Cannot get DTC address while another batch is executing.".to_string(),
            ));
        }
        self.begin_command();
        // A MARS primary holds a session only while a command runs, so this one
        // is admitted like any other; without recovery, as without MARS.
        if self.mars.is_some() {
            self.check_connection(None, None, false, None).await?;
        }
        let mars_txn_guard = self.stamp_mars_transaction(&mut None, None).await?;
        let transaction = TransactionManagementRequest::new(
            TransactionManagementType::GetDtcAddress,
            &self.execution_context,
        );
        let mut packet_writer =
            transaction.create_packet_writer(self.transport.as_writer(), None, None);
        transaction.serialize(&mut packet_writer).await?;
        drop(mars_txn_guard);

        // GetDtcAddress returns a result set, unlike other transaction commands
        // Set up execution state for result iteration (similar to execute())
        let metadata = self.next_rowset().await?;
        if metadata.is_none() {
            self.execution_context.set_has_open_batch(false);
            self.current_metadata = None;
            self.commit_mars_batch_env_if_dirty();
            self.release_mars_primary_session_if_clean();
        } else {
            self.current_metadata = metadata;
            self.execution_context.set_has_open_batch(true);
        }

        Ok(())
    }

    #[instrument(skip(self), level = "info")]
    pub(crate) async fn consume_transaction_response(&mut self) -> TdsResult<()> {
        self.interrupted_read_settled = false;
        let mut collected_errors: Vec<SqlErrorInfo> = Vec::new();
        let mut done_more_count = 0u32;
        loop {
            let token = match self.next_response_token(&ParserContext::None(())).await {
                Ok(token) => token,
                Err(error) => {
                    self.abort_mars_batch_env_if_dirty();
                    return Err(error);
                }
            };

            match token {
                Tokens::DoneInProc(done) | Tokens::DoneProc(done) | Tokens::Done(done) => {
                    info!("done while consume_transaction_response: {:?}", done);

                    if done.has_error() && collected_errors.is_empty() {
                        self.abort_mars_batch_env_if_dirty();
                        return Err(crate::error::Error::ProtocolError(
                            "Server reported error in DONE token without preceding ERROR token"
                                .to_string(),
                        ));
                    }

                    let count = self.count_map.entry(done.cur_cmd).or_insert(0);
                    // Use saturating_add to prevent integer overflow from malicious/corrupted TDS responses
                    *count = count.saturating_add(done.row_count);

                    if !done.has_more() {
                        info!("No more rows for current command: {:?}", done.cur_cmd);
                        if !collected_errors.is_empty() {
                            self.abort_mars_batch_env_if_dirty();
                            return Err(crate::error::Error::from_sql_errors(collected_errors));
                        }
                        break;
                    }
                    // MS-TDS 2.2.7.6: DONE_MORE means more tokens follow before
                    // the response ends (e.g. chained commit+begin or multi-DONE
                    // error). Keep reading through the final DONE.
                    done_more_count += 1;
                    if done_more_count > 10_000 {
                        self.abort_mars_batch_env_if_dirty();
                        return Err(crate::error::Error::ProtocolError(
                            "Too many DONE tokens with DONE_MORE in transaction response"
                                .to_string(),
                        ));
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
                    if let Err(error) = self.apply_env_change_token(&env_change) {
                        self.abort_mars_batch_env_if_dirty();
                        return Err(error);
                    }
                    continue;
                }
                Tokens::SessionState(session_state) => {
                    if let Err(error) = self.apply_session_state_token(&session_state) {
                        self.abort_mars_batch_env_if_dirty();
                        return Err(error);
                    }
                    continue;
                }
                _ => {
                    self.abort_mars_batch_env_if_dirty();
                    return Err(crate::error::Error::ProtocolError(format!(
                        "Unexpected token while reading transaction request response: {token:?}"
                    )));
                }
            }
        }

        self.commit_mars_batch_env_if_dirty();
        Ok(())
    }
}
