// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

impl TdsClient {
    /// Requests that the connection be reset before the next request is
    /// processed by the server, to support connection pooling.
    ///
    /// This sets the RESETCONNECTION (or RESETCONNECTIONSKIPTRAN) status bit on
    /// the first packet of the next SQL Batch, RPC, or Transaction Manager
    /// request sent on this connection (MS-TDS section 2.2.3.1.2). The server
    /// resets the session state back to its login defaults — equivalent to
    /// `sp_reset_connection` — before processing that request. The request is
    /// one-shot: it is cleared once the next such request has been sent.
    ///
    /// # Parameters
    /// - `preserve_transaction` — when `true`, use
    ///   RESETCONNECTIONSKIPTRAN so a local or enlisted/distributed transaction
    ///   survives. The ODBC pool always passes `false`; low-level TDS consumers
    ///   should pass `true` only when a transaction must outlive the reset.
    ///
    /// # Client-side state is dropped immediately
    /// The session-bound caches (prepared handles, their Always Encrypted
    /// describe metadata, in-flight capture state), the accumulated
    /// session-recovery state, and the negotiated DATABASE / LANGUAGE /
    /// COLLATION are reset here, at arm time, rather than when the
    /// acknowledgement arrives. The server *will* reset the session before it
    /// processes the next request, so continuing to serve a borrower from those
    /// caches in the meantime is never correct: a cached prepared handle would
    /// be sent on a request whose own header bit is about to drop it
    /// server-side, which is how msodbcsql produces "Could not find prepared
    /// statement with handle N" (native 8179) across a pool reset.
    ///
    /// Dropping them eagerly is conservative — the worst case is re-preparing a
    /// statement that a deferred reset had not yet invalidated — and it removes
    /// the window without costing a round trip. msodbcsql does the same for its
    /// cached database/language/collation (`sqlcmisc.cpp:2373-2461`); it simply
    /// does not extend it to prepared handles.
    ///
    /// The acknowledgement is verified by the client itself: the response to the
    /// request that carries the bit must contain the server's `ResetConnection`
    /// ENVCHANGE. If it does not, that request fails with
    /// [`Error::ConnectionResetNotAcknowledged`](crate::error::Error::ConnectionResetNotAcknowledged)
    /// and the connection is marked dead, so a pool cannot hand out a session
    /// that was never reset. Verification therefore does not depend on the
    /// consumer issuing any particular request after arming.
    pub fn prepare_reset_connection(&mut self, preserve_transaction: bool) {
        let Ok(mut call) = self.primary_call() else {
            if let Some(mars) = &self.mars {
                mars.mark_unrecoverable();
            }
            self.transport.mark_known_dead();
            return;
        };
        call.prepare_reset_connection_impl(preserve_transaction);
        call.complete(())
    }

    pub(super) fn prepare_reset_connection_impl(&mut self, preserve_transaction: bool) {
        if let Some(mars) = self.mars.clone() {
            if let Err(err) = self.try_prepare_reset_connection(preserve_transaction) {
                warn!(%err, "prepare_reset_connection called on non-quiescent MARS connection; retiring connection");
                mars.mark_unrecoverable();
                self.transport.mark_known_dead();
            }
            return;
        }
        let mode = match preserve_transaction {
            true => ResetConnectionMode::ResetSkipTran,
            false => ResetConnectionMode::Reset,
        };
        self.transport.as_writer().set_reset_mode(mode);
        self.reset_state = ResetAckState::Armed(mode);
        // A full reset discards the server-side transaction, so mirror that here.
        // Leaving a stale descriptor would make `has_active_transaction()` report
        // a transaction the carrying request is itself about to destroy, and the
        // next caller would send a TM rollback for it — which the server answers
        // with 3903 ("no corresponding BEGIN TRANSACTION"), failing the checkout.
        // RESETCONNECTIONSKIPTRAN deliberately preserves the transaction, so the
        // descriptor must survive in that mode.
        if !preserve_transaction {
            self.execution_context.set_transaction_descriptor(0);
        }
        // Mirror the reset the server will apply before the next request, so no
        // borrower is served from state the reset is about to invalidate.
        self.recovery_context.session_state_table.reset();
        self.clear_session_bound_caches();
        self.negotiated_settings.restore_login_defaults();
    }

    /// Executes a SQL batch and positions on its **first navigable result**,
    /// returning that result's [`StatementResult`].
    ///
    /// Navigation is statement-wise (lossless): a no-row statement that carries
    /// a row count or produced a message is surfaced as its own
    /// [`StatementResult::NoRows`]; a pure no-op statement (e.g. a bare
    /// `CREATE TABLE`) is collapsed. Advance through the rest of the batch with
    /// [`advance()`](Self::advance), or skip straight to row-returning result
    /// sets with [`advance_to_rows()`](Self::advance_to_rows).
    ///
    /// # Parameters
    /// - `sql_command` — raw T-SQL text to execute.
    /// - `options` — per-command [`ExecuteOptions`] (timeout, cancellation,
    ///   Always Encrypted override, [statement-error mode](ExecuteOptions::on_error)).
    ///   Pass `()` for defaults.
    ///
    /// # Errors
    /// Returns [`UsageError`](crate::error::Error::UsageError) if a previous
    /// batch is still open. When the first statement fails, returns
    /// [`SqlServerError`](crate::error::Error::SqlServerError); under
    /// [`BatchErrorMode::Continue`] the batch is left open so
    /// [`advance()`](Self::advance) reaches the statements after it.
    #[instrument(skip(self, options), level = "info")]
    pub async fn execute<'a>(
        &mut self,
        sql_command: String,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let mut call = self.primary_call()?;
        let result = call.execute_batch(sql_command, options.into(), true).await;
        call.complete(result)
    }

    pub(super) async fn execute_batch(
        &mut self,
        sql_command: String,
        options: ExecuteOptions<'_>,
        allow_recovery: bool,
    ) -> TdsResult<StatementResult> {
        if let Err(err) = self
            .send_query_batch_inner(sql_command, options, allow_recovery)
            .await
        {
            self.abort_mars_batch_env_if_dirty();
            self.release_mars_primary_session_if_clean();
            return Err(err);
        }
        match self.advance_to_result_boundary().await {
            Ok(boundary) => Ok(self.apply_result_boundary(boundary)),
            Err(err) => {
                if !self.has_open_batch() {
                    self.abort_mars_batch_env_if_dirty();
                    self.release_mars_primary_session_if_clean();
                }
                Err(err)
            }
        }
    }

    /// Applies a concrete isolation level and fully drains the response without
    /// reconnecting. Intended for connection-pool initialization and checkout.
    ///
    /// On reuse, call [`prepare_reset_connection`](Self::prepare_reset_connection)
    /// first; the carrier must receive its reset acknowledgement. `NoChange` and
    /// active transactions are rejected. Statement-error continuation is ignored.
    ///
    /// Recovery policy for later application commands is unchanged. A pool must
    /// discard the connection if this operation fails or is interrupted.
    pub async fn initialize_session<'a>(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let mut call = self.primary_call()?;
        let result = call.initialize_session_impl(isolation_level, options).await;
        call.complete(result)
    }

    pub(super) async fn initialize_session_impl<'a>(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let sql = match isolation_level {
            TransactionIsolationLevel::ReadUncommitted => {
                "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED"
            }
            TransactionIsolationLevel::ReadCommitted => {
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"
            }
            TransactionIsolationLevel::RepeatableRead => {
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"
            }
            TransactionIsolationLevel::Serializable => {
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"
            }
            TransactionIsolationLevel::Snapshot => "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
            TransactionIsolationLevel::NoChange => {
                return Err(UsageError(
                    "Session initialization requires a concrete isolation level".into(),
                ));
            }
        };
        if self.has_active_transaction() {
            return Err(UsageError(
                "Cannot initialize a session with an active transaction".into(),
            ));
        }
        let mut options = options.into();
        Self::note_on_error_ignored(options.on_error);
        options.on_error = BatchErrorMode::Abort;
        self.execute_batch(sql.to_owned(), options, false).await?;
        self.close_query_impl().await?;
        if self.reset_pending() {
            self.mark_connection_dead();
            return Err(crate::error::Error::ConnectionResetNotAcknowledged);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn send_query_batch(
        &mut self,
        sql_command: String,
        options: ExecuteOptions<'_>,
    ) -> TdsResult<()> {
        self.send_query_batch_inner(sql_command, options, true)
            .await
    }

    /// Runs the batch-execution prologue and sends a SQL batch to the wire:
    /// sets the per-command Always Encrypted setting, rejects a re-entrant call,
    /// reconnects if needed, stores the timeout / cancel handle, and serializes
    /// the batch. The caller then consumes the response via
    /// [`advance_to_result_boundary`](Self::advance_to_result_boundary).
    pub(super) async fn send_query_batch_inner(
        &mut self,
        sql_command: String,
        options: ExecuteOptions<'_>,
        allow_recovery: bool,
    ) -> TdsResult<()> {
        let ExecuteOptions {
            timeout,
            cancel,
            column_encryption,
            on_error,
        } = options;
        self.current_command_ce_setting = column_encryption;

        if self.command_is_busy() {
            return Err(crate::error::Error::UsageError(
                ALREADY_EXECUTING_ERROR.to_string(),
            ));
        };

        self.begin_command();
        let reconnect_elapsed = self
            .check_connection(timeout, cancel, allow_recovery, None)
            .await?;
        // After the request boundary, which puts the mode back to `Abort`.
        self.batch_error_mode = on_error;
        let budget = Self::deduct_timeout(timeout, reconnect_elapsed);
        let resolved = budget.into_timeout()?;
        let mut timeout = resolved.seconds();
        let request_timeout = resolved.duration();

        // Store timeout and cancel handle for this operation
        self.remaining_request_timeout = request_timeout;
        self.cancel_handle = cancel.map(|handle| handle.child_handle());

        self.transport.reset_reader();
        let _mars_txn_guard = self.stamp_mars_transaction(&mut timeout, cancel).await?;
        let send_started = self.request_timeout_start();
        let batch = SqlBatch::new(sql_command, &self.execution_context);
        let mut packet_writer =
            batch.create_packet_writer(self.transport.as_writer(), timeout, cancel);
        let serialize_result = batch.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        self.finish_send(serialize_result, message).await?;
        drop(_mars_txn_guard);
        if let Some(start) = send_started {
            self.update_remaining_timeout(start);
        }
        Ok(())
    }

    /// Executes a parameterized query via `sp_executesql`, positioning on its
    /// first navigable result.
    ///
    /// The SQL text and parameter declarations are sent as positional RPC
    /// arguments. Each of `named_params` must have a `name` (e.g. `@id`): it is
    /// declared under that name in `@params`, in list order. The values
    /// themselves are sent unnamed in the same order, so the server binds them
    /// by ordinal instead of matching names. Output values are still reported
    /// under their names by [`get_return_values`](Self::get_return_values).
    ///
    /// This is the primary path for parameterized queries; prefer it over
    /// string interpolation to avoid SQL injection and benefit from plan
    /// caching on the server.
    ///
    /// # Parameters
    /// - `sql` — parameterized T-SQL statement.
    /// - `named_params` — parameter values. Build with [`RpcParameter::new`].
    /// - `options` — per-command [`ExecuteOptions`]; set
    ///   [`column_encryption`](ExecuteOptions::column_encryption) to override
    ///   Always Encrypted for this call. Pass `()` for defaults.
    #[instrument(skip(self, named_params, options), level = "info")]
    pub async fn execute_sp_executesql<'a>(
        &mut self,
        sql: String,
        named_params: Vec<RpcParameter>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let mut call = self.primary_call()?;
        let result = call
            .execute_sp_executesql_impl(sql, named_params, options)
            .await;
        call.complete(result)
    }

    pub(super) async fn execute_sp_executesql_impl<'a>(
        &mut self,
        sql: String,
        mut named_params: Vec<RpcParameter>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let ExecuteOptions {
            timeout: timeout_sec,
            cancel: cancel_handle,
            column_encryption,
            on_error,
        } = options.into();
        Self::note_on_error_ignored(on_error);
        self.current_command_ce_setting = column_encryption;

        if self.command_is_busy() {
            return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
        };
        RpcParameter::reject_data_at_exec(named_params.iter())?;

        let mut params_list_as_string = String::new();
        build_parameter_list_string(&named_params, &mut params_list_as_string)?;
        let statement = RequestText::new(sql)?;
        let declaration = RequestText::new(params_list_as_string)?;

        // Always Encrypted: when the connection enabled column encryption and the
        // server acknowledged the feature, ask the server which parameters need
        // encryption and encrypt them in place before sending the real RPC.
        self.ensure_force_column_encryption_supported(named_params.iter())?;
        let (mut timeout_sec, request_timeout, database_collation) =
            self.prepare_rpc_command(timeout_sec, cancel_handle).await?;
        self.ensure_parameter_features_supported(named_params.iter())?;

        if self.should_encrypt_parameters() && !named_params.is_empty() {
            self.encrypt_parameters(
                statement.as_str(),
                declaration.as_str(),
                &mut named_params,
                timeout_sec,
                cancel_handle,
            )
            .await?;
            // The describe round-trip closes its own batch, which clears the
            // per-operation timeout/cancel state; restore it for the real RPC.
            self.remaining_request_timeout = request_timeout;
            self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());
        }

        let _mars_txn_guard = self
            .stamp_mars_transaction(&mut timeout_sec, cancel_handle)
            .await?;
        let rpc =
            self.build_sp_executesql_rpc(statement, declaration, named_params, &database_collation);
        self.output_names_by_ordinal = rpc.output_names_by_ordinal(std::iter::empty());

        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        let serialize_result = rpc.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        drop(rpc);
        self.finish_send(serialize_result, message).await?;
        drop(_mars_txn_guard);

        self.position_on_first_result().await
    }

    pub(super) async fn execute_sp_execute_batch<'a, I>(
        &mut self,
        statement_id: StatementId,
        rows: I,
        options: impl Into<ExecuteOptions<'a>>,
        preserve_rows: bool,
    ) -> TdsResult<PreparedBatchResult>
    where
        I: IntoIterator<Item = TdsResult<(usize, Vec<RpcParameter>)>>,
    {
        let Some(handle) = self.prepared_handle_get(statement_id) else {
            return Err(UsageError(
                "Cannot execute. Given prepared statement is not materialized on this connection"
                    .to_string(),
            ));
        };

        let ExecuteOptions {
            timeout: mut timeout_sec,
            cancel: cancel_handle,
            column_encryption,
            on_error,
        } = options.into();
        Self::note_on_error_ignored(on_error);
        self.current_command_ce_setting = column_encryption;
        self.remaining_request_timeout = timeout_sec
            .filter(|seconds| *seconds > 0)
            .map(|seconds| Duration::from_secs(u64::from(seconds)));
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());
        self.transport.reset_reader();

        let database_collation = self.negotiated_settings.database_collation;
        let vector_version = self.negotiated_settings.vector_version();
        let mars_txn_guard = self
            .stamp_mars_transaction(&mut timeout_sec, cancel_handle)
            .await?;
        let send_started = self.request_timeout_start();
        let rows = rows.into_iter();
        let mut packet_writer = PacketType::RpcRequest.create_packet_writer(
            self.transport.as_writer(),
            timeout_sec,
            cancel_handle,
        );
        let (row_count, _) = rows.size_hint();
        let mut row_indices = Vec::with_capacity(row_count);
        let mut first = true;
        let serialization_result = async {
            for row in rows {
                // A row's parameters are all converted before any of its bytes
                // reach the writer, so a build failure leaves no partial
                // command behind: skipping it keeps the batch well-formed and
                // the connection synchronised. msodbcsql reaches the same end
                // state by retracting the started command with
                // RPCBATCH_IGNORELAST (tdsrpc.cpp:258-268); it needs the byte
                // because it streams conversion straight into the RPC buffer.
                let Ok((row_index, mut positional_params)) = row else {
                    continue;
                };
                RpcParameter::reject_data_at_exec(positional_params.iter())?;
                for param in &positional_params {
                    param.ensure_vector_version_supported(vector_version)?;
                }
                if positional_params
                    .iter()
                    .any(RpcParameter::force_column_encryption)
                {
                    return Err(UsageError(
                        "Batched prepared execution does not support ForceColumnEncryption."
                            .to_string(),
                    ));
                }
                let handle_parameter =
                    RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(handle)));
                if !SqlRpc::try_write_sp_execute_batch_within_packet(
                    &handle_parameter,
                    &positional_params,
                    &database_collation,
                    &mut packet_writer,
                    first,
                ) {
                    positional_params.insert(0, handle_parameter);
                    let rpc = SqlRpc::new_batch_command(
                        RpcType::ProcId(RpcProcs::Execute),
                        Some(positional_params),
                        None,
                        &database_collation,
                        &self.execution_context,
                        first,
                    );
                    rpc.serialize_batch_command(&mut packet_writer, first)
                        .await?;
                }
                first = false;
                row_indices.push(row_index);
            }
            if first {
                return Err(UsageError(
                    "Prepared RPC batch contains no executable rows".to_string(),
                ));
            }
            packet_writer.finalize().await
        }
        .await;
        let message = packet_writer.suspend();
        self.finish_send(serialization_result, message).await?;
        drop(mars_txn_guard);
        if let Some(start) = send_started {
            self.update_remaining_timeout(start);
        }

        let result = if preserve_rows {
            let mut remaining = row_indices.into_iter();
            self.prepared_batch = Some(Box::new(PreparedBatchReadState {
                current: remaining.next().map(PreparedBatchReadState::next_row),
                remaining,
                completed: Vec::new(),
                discarded: None,
            }));
            self.current_result_set_has_been_read_till_end = true;
            self.current_metadata = None;
            self.advance_prepared_batch().await.map(|_| {
                self.take_prepared_batch_results()
                    .unwrap_or(PreparedBatchResult {
                        rows: Vec::new(),
                        complete: true,
                    })
            })
        } else {
            self.drain_prepared_batch(row_indices).await
        };
        if result.is_err() {
            self.prepared_batch = None;
            self.execution_context.set_has_open_batch(false);
            self.abort_mars_batch_env_if_dirty();
            self.current_result_set_has_been_read_till_end = true;
            self.current_metadata = None;
        }
        result
    }
}
