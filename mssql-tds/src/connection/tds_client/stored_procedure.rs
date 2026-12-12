// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

impl TdsClient {
    /// Executes a stored procedure via the TDS RPC protocol.
    ///
    /// Sends an `sp_executesql`-style RPC request for the named procedure.
    /// Parameters can be supplied positionally, by name, or both. If the
    /// procedure returns result sets, read the rows of each and move between
    /// result sets with [`advance_to_rows()`](Self::advance_to_rows). After all
    /// result sets are consumed, retrieve output parameters with
    /// [`get_return_values()`](Self::get_return_values).
    ///
    /// Only one batch may be active at a time — calling this while a previous
    /// result set is unread returns [`Error::UsageError`](crate::error::Error::UsageError).
    ///
    /// # Cancel / Timeout
    ///
    /// Pass `timeout_sec` to cap server-side execution time, or supply a
    /// [`CancelHandle`] to cancel the operation cooperatively from another
    /// task.
    #[instrument(
        skip(self, positional_parameters, named_parameters, options),
        level = "info"
    )]
    pub async fn execute_stored_procedure<'a>(
        &mut self,
        stored_procedure_name: String,
        positional_parameters: Option<Vec<RpcParameter>>,
        named_parameters: Option<Vec<RpcParameter>>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let mut call = self.primary_call()?;
        let result = call
            .execute_stored_procedure_inner(
                stored_procedure_name,
                positional_parameters,
                named_parameters,
                options.into(),
                None,
            )
            .await;
        call.complete(result)
    }

    /// Execute a stored procedure only on the specified physical connection.
    ///
    /// If session recovery replaces that connection, returns a usage error
    /// without sending the requested RPC.
    pub async fn execute_stored_procedure_on_connection<'a>(
        &mut self,
        stored_procedure_name: String,
        positional_parameters: Option<Vec<RpcParameter>>,
        named_parameters: Option<Vec<RpcParameter>>,
        options: impl Into<ExecuteOptions<'a>>,
        connection_id: uuid::Uuid,
    ) -> TdsResult<StatementResult> {
        let mut call = self.primary_call()?;
        let result = call
            .execute_stored_procedure_inner(
                stored_procedure_name,
                positional_parameters,
                named_parameters,
                options.into(),
                Some(connection_id),
            )
            .await;
        call.complete(result)
    }

    pub(super) async fn execute_stored_procedure_inner<'a>(
        &mut self,
        stored_procedure_name: String,
        positional_parameters: Option<Vec<RpcParameter>>,
        named_parameters: Option<Vec<RpcParameter>>,
        options: ExecuteOptions<'a>,
        connection_id: Option<uuid::Uuid>,
    ) -> TdsResult<StatementResult> {
        let ExecuteOptions {
            timeout: timeout_sec,
            cancel: cancel_handle,
            column_encryption,
            on_error,
        } = options;
        Self::note_on_error_ignored(on_error);
        self.current_command_ce_setting = column_encryption;

        let mut positional_parameters = positional_parameters;
        let mut named_parameters = named_parameters;

        if self.command_is_busy() {
            return Err(crate::error::Error::UsageError(
                ALREADY_EXECUTING_ERROR.to_string(),
            ));
        };

        RpcParameter::reject_data_at_exec(
            positional_parameters
                .iter()
                .flatten()
                .chain(named_parameters.iter().flatten()),
        )?;

        self.begin_command();
        let reconnect_elapsed = self.check_and_reconnect(timeout_sec, cancel_handle).await?;
        if connection_id.is_some_and(|id| id != self.client_connection_id()) {
            return Err(crate::error::Error::UsageError(
                "The physical connection changed during session recovery".into(),
            ));
        }
        let budget = Self::deduct_timeout(timeout_sec, reconnect_elapsed);
        let resolved = budget.into_timeout()?;
        let mut timeout_sec = resolved.seconds();
        let request_timeout = resolved.duration();

        // Store timeout and cancel handle for this operation
        self.remaining_request_timeout = request_timeout;
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());

        self.transport.reset_reader();

        // Always Encrypted: when the connection enabled column encryption and the
        // server acknowledged the feature, ask the server which parameters need
        // encryption (via `sp_describe_parameter_encryption` against an `EXEC`
        // form of the call) and encrypt them in place before sending the real
        // stored-procedure RPC. Positional parameters are described under
        // synthetic names bound by position; named parameters bind by name.
        self.ensure_parameter_features_supported(
            positional_parameters
                .iter()
                .flatten()
                .chain(named_parameters.iter().flatten()),
        )?;
        let has_positional = positional_parameters
            .as_ref()
            .is_some_and(|p| !p.is_empty());
        let has_named = named_parameters
            .as_ref()
            .is_some_and(|p| p.iter().any(|param| param.name.is_some()));
        if self.should_encrypt_parameters() && (has_positional || has_named) {
            let (tsql, params_decl) = Self::build_stored_procedure_describe_request(
                &stored_procedure_name,
                positional_parameters.as_deref().unwrap_or(&[]),
                named_parameters.as_deref().unwrap_or(&[]),
            )?;

            // Assemble one slice of mutable references in declaration order
            // (positional first, then named) so the describe result maps back by
            // ordinal (positional) or name (named).
            let mut combined: Vec<&mut RpcParameter> = Vec::new();
            if let Some(positional) = positional_parameters.as_mut() {
                combined.extend(positional.iter_mut());
            }
            if let Some(named) = named_parameters.as_mut() {
                combined.extend(named.iter_mut());
            }

            self.encrypt_combined_parameters(
                &tsql,
                &params_decl,
                &mut combined,
                timeout_sec,
                cancel_handle,
            )
            .await?;

            // The describe round-trip closes its own batch, which clears
            // the per-operation timeout/cancel state; restore it for the
            // real RPC.
            self.remaining_request_timeout = request_timeout;
            self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());
            self.transport.reset_reader();
        }

        if connection_id.is_some_and(|id| id != self.client_connection_id()) {
            return Err(crate::error::Error::UsageError(
                "The physical connection changed during session recovery".into(),
            ));
        }
        let database_collation = self.negotiated_settings.database_collation;

        let _mars_txn_guard = self
            .stamp_mars_transaction(&mut timeout_sec, cancel_handle)
            .await?;
        let rpc = SqlRpc::new(
            RpcType::Named(stored_procedure_name),
            positional_parameters,
            named_parameters,
            &database_collation,
            &self.execution_context,
        );

        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        let serialize_result = rpc.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        drop(rpc);
        self.finish_send(serialize_result, message).await?;
        drop(_mars_txn_guard);

        self.position_on_first_result().await
    }

    /// Prepares a parameterized statement via `sp_prepare`, returning the
    /// [`StatementId`] it issues for the statement.
    ///
    /// The server handle stays inside the client, keyed by that id, alongside
    /// the statement's cached Always Encrypted metadata. Pass the id to
    /// [`execute_sp_execute()`](Self::execute_sp_execute) for repeated execution
    /// without re-parsing, and to
    /// [`execute_sp_unprepare()`](Self::execute_sp_unprepare) when the statement
    /// is no longer needed.
    ///
    /// Drains the token stream internally — no rows are returned.
    ///
    /// # Arguments
    ///
    /// * `sql` — the parameterized T-SQL statement to prepare. Parameter
    ///   placeholders (e.g. `@p1`, `@db_name`) referenced here must be
    ///   declared in `named_params`.
    /// * `named_params` — declarations of the statement's parameters. Only
    ///   the `name` and SQL `type` of each entry are used to build the
    ///   `@params` declaration string passed to `sp_prepare`; any values
    ///   carried by the entries are ignored. Supply the actual parameter
    ///   values later on the matching
    ///   [`execute_sp_execute()`](Self::execute_sp_execute) call.
    /// # Recovery
    ///
    /// Unlike the other prepared RPCs, this method reconnects
    /// before sending. This is safe because `sp_prepare` accepts no existing
    /// handle that recovery could invalidate; the handle it records belongs to
    /// the resulting live session. Prefer the managed
    /// [`execute_prepared`](Self::execute_prepared) / [`unprepare`](Self::unprepare) API.
    #[allow(dead_code)]
    #[instrument(skip(self, named_params, options), level = "info")]
    pub(super) async fn execute_sp_prepare<'a>(
        &mut self,
        sql: String,
        named_params: Vec<RpcParameter>,
        command_started: bool,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementId> {
        let ExecuteOptions {
            timeout: timeout_sec,
            cancel: cancel_handle,
            column_encryption,
            on_error,
        } = options.into();
        Self::note_on_error_ignored(on_error);
        self.current_command_ce_setting = column_encryption;

        let reconnect_elapsed = if command_started {
            Duration::ZERO
        } else {
            if self.command_is_busy() {
                return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
            }
            self.begin_command();
            self.check_and_reconnect(timeout_sec, cancel_handle).await?
        };
        let budget = Self::deduct_timeout(timeout_sec, reconnect_elapsed);
        let resolved = budget.into_timeout()?;
        let mut timeout_sec = resolved.seconds();
        let request_timeout = resolved.duration();

        // Store timeout and cancel handle for this operation
        self.remaining_request_timeout = request_timeout;
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());

        self.transport.reset_reader();

        let database_collation = self.negotiated_settings.database_collation;

        // Build the comma separated list of parameters
        let mut params_list_as_string = String::new();

        build_parameter_list_string(&named_params, &mut params_list_as_string)?;
        let statement = RequestText::new(sql)?;
        let declaration = RequestText::new(params_list_as_string)?;

        // Always Encrypted: describe the statement's parameters now (serving from
        // or populating the query-metadata cache) and pin the result under the
        // statement's id so a later sp_execute can encrypt values without
        // describing again. sp_prepare itself sends no user parameter values, so
        // nothing is encrypted here.
        self.ensure_parameter_features_supported(named_params.iter())?;
        let describe_for_cache = if self.should_encrypt_parameters() && !named_params.is_empty() {
            let has_output = named_params.iter().any(|p| p.is_output());
            let describe = self
                .describe_parameters_cached(
                    statement.as_str(),
                    declaration.as_str(),
                    has_output,
                    timeout_sec,
                    cancel_handle,
                )
                .await?;
            // A describe round-trip (on a cache miss) closes its own batch and
            // clears the per-operation timeout/cancel state; restore it for the
            // prepare RPC.
            self.remaining_request_timeout = request_timeout;
            self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());
            self.transport.reset_reader();
            Some(describe)
        } else {
            None
        };

        let execute_sql_statement_parameter = RpcParameter::request_text(statement);
        let params_parameter = RpcParameter::request_text(declaration);

        let output_handler_value = SqlType::Int(None);

        let output_handler_parameter = RpcParameter::new(
            None,
            StatusFlags::BY_REF_VALUE, // Output parameter
            output_handler_value,
        );

        // Create the parameter list for positional parameters of sp_prepare.
        let positional_parameters_vec = vec![
            output_handler_parameter,
            params_parameter,
            execute_sql_statement_parameter,
        ];
        let positional_parameters = Some(positional_parameters_vec);

        // Build the RPC request.
        // sp_prepare's RPC contract is fixed: @handle (output int), @params (ntext),
        // @stmt (ntext), @options (int, optional). It does not accept any user
        // parameter values; those are sent later on sp_execute (or together on
        // sp_prepexec / sp_executesql). Forwarding `named_params` here causes the
        // server to surface "Procedure expects parameter '@options' of type 'int'."
        // for any non-int user parameter type.
        let _mars_txn_guard = self
            .stamp_mars_transaction(&mut timeout_sec, cancel_handle)
            .await?;
        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::Prepare),
            positional_parameters,
            None,
            &database_collation,
            &self.execution_context,
        );

        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        let serialize_result = rpc.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        drop(rpc);
        self.finish_send(serialize_result, message).await?;
        drop(_mars_txn_guard);

        // Drain to completion to get output parameters and any server errors.
        let server_errors = self.drain_stream_or_retire().await?;

        // We need to get the return value, and then extract the handle from it.
        // If the server reported errors during prepare, surface them instead of a
        // generic ProtocolError so callers can see the underlying SQL Server
        // diagnostic.
        if !server_errors.is_empty() {
            self.abort_mars_batch_env_if_dirty();
            return Err(crate::error::Error::from_sql_errors(server_errors));
        }
        self.commit_mars_batch_env_if_dirty();
        if self.return_values.len() == 1 {
            let returned_parameter = self.return_values.first().unwrap();
            if let ColumnValues::Int(handle) = &returned_parameter.value {
                let handle = *handle;
                let statement_id = self.issue_statement_id();
                let previous = self.prepared_handle_insert(statement_id, handle);
                debug_assert!(
                    previous.is_none(),
                    "prepared handle map overwrote a live entry for a reused StatementId"
                );
                if let Some(describe) = describe_for_cache {
                    self.prepared_param_encryption_insert(statement_id, describe);
                }
                Ok(statement_id)
            } else {
                Err(crate::error::Error::ProtocolError(
                    "Expected an integer value".to_string(),
                ))
            }
        } else {
            Err(crate::error::Error::ProtocolError(
                "Expected exactly one output parameter".to_string(),
            ))
        }
    }

    /// Releases a prepared statement handle via `sp_unprepare`.
    ///
    /// Frees server-side resources associated with the handle returned by
    /// [`execute_sp_prepare()`](Self::execute_sp_prepare) or
    /// [`execute_sp_prepexec()`](Self::execute_sp_prepexec).
    ///
    /// # Recovery
    ///
    /// This method never reconnects. `sp_unprepare` releases an *existing*
    /// server handle, so once the connection has reconnected that handle is
    /// already gone — reusing it hits SQL Server error 8179. Staleness needs no
    /// caller check: a reconnect clears `prepared_handles`, so an id with no
    /// entry is skipped below without an RPC; on a dead connection the send
    /// fails and its error is propagated. Forcing recovery, if ever wanted, is
    /// the caller's job (see
    /// [`check_and_reconnect`](Self::check_and_reconnect)).
    /// A low-level wire call with caller-owned recovery — prefer the
    /// managed [`execute_prepared`](Self::execute_prepared) / [`unprepare`](Self::unprepare) API.
    ///
    /// Drops `statement_id`'s handle and cached Always Encrypted metadata from
    /// the client's maps once a send is attempted, whether or not it succeeds:
    /// the server may have dropped the plan even if the response is lost.
    /// Before any send starts, cancellation retains both entries for retry.
    ///
    /// `command_started`: `true` when the caller already opened the command
    /// boundary via `begin_command` (as `unprepare` does before recovery, so the
    /// reconnect's info messages survive); `false` opens it here. It does not
    /// affect recovery — this method never reconnects.
    #[instrument(skip(self, options), level = "info")]
    pub(super) async fn execute_sp_unprepare<'a>(
        &mut self,
        statement_id: StatementId,
        command_started: bool,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        if !command_started {
            if self.command_is_busy() {
                return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
            }
            self.begin_command();
        }
        // No reconnect here — recovery is caller-owned (see this method's
        // `# Recovery` docs).

        let ExecuteOptions {
            timeout: timeout_sec,
            cancel: cancel_handle,
            on_error,
            ..
        } = options.into();
        Self::note_on_error_ignored(on_error);

        // Store timeout and cancel handle for this operation
        let budget = Self::deduct_timeout(timeout_sec, Duration::ZERO);
        let resolved = budget.into_timeout()?;
        let mut timeout_sec = resolved.seconds();
        let request_timeout = resolved.duration();
        self.remaining_request_timeout = request_timeout;
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());

        self.transport.reset_reader();

        let Some(handle) = self.prepared_handle_get(statement_id) else {
            return Ok(());
        };

        let database_collation = self.negotiated_settings.database_collation;

        let handle_value = SqlType::Int(Some(handle));
        let handle_parameter = RpcParameter::new(None, StatusFlags::NONE, handle_value);

        let positional_parameters_vec = vec![handle_parameter];
        let positional_parameters = Some(positional_parameters_vec);

        // Build the RPC request.
        let mars_txn_guard = self
            .stamp_mars_transaction(&mut timeout_sec, cancel_handle)
            .await?;
        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::Unprepare),
            positional_parameters,
            None,
            &database_collation,
            &self.execution_context,
        );

        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        let serialize_result = rpc.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        drop(rpc);
        if message.send_attempted() {
            self.prepared_handle_remove(statement_id);
            self.prepared_param_encryption_remove(statement_id);
        }
        self.finish_send(serialize_result, message).await?;
        drop(mars_txn_guard);

        // Drain the result set. A successful unprepare returns no results,
        // but surface any server errors collected during the drain instead of
        // silently discarding them.
        let server_errors = self.drain_stream_or_retire().await?;
        if !server_errors.is_empty() {
            self.abort_mars_batch_env_if_dirty();
            return Err(crate::error::Error::from_sql_errors(server_errors));
        }
        self.commit_mars_batch_env_if_dirty();
        Ok(())
    }

    pub(super) async fn unprepare_orphan(
        &mut self,
        orphaned: &mut Option<StatementId>,
        options: ExecuteOptions<'_>,
    ) -> TdsResult<()> {
        let Some(id) = *orphaned else {
            return Ok(());
        };
        let cancel = options.cancel;
        let result = self.execute_sp_unprepare(id, true, options).await;
        if !self.prepared_handle_contains(id) {
            *orphaned = None;
        }
        result?;
        if cancel.is_some_and(|handle| handle.cancel_token.is_cancelled()) {
            return Err(crate::error::Error::OperationCancelledError(
                "Request was cancelled during orphan cleanup".to_string(),
            ));
        }
        Ok(())
    }
}
