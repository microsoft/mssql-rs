// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

/// `sp_prepexecrpc`'s procedure-name argument is a bounded `nvarchar(4000)`.
const PROCEDURE_NAME_MAX_CHARS: usize = 4000;

impl TdsClient {
    /// Whether [`execute_prepared`](Self::execute_prepared) would run
    /// `statement` through `sp_execute`, sending no parameter declaration: the
    /// client still holds its live handle, and the pre-send connection check
    /// will not recover the session first. A reconnect or connection reset
    /// clears the handles, so either makes the next execute re-declare through
    /// `sp_prepexec`. A socket that dies, or a liveness check interval that
    /// ends, after this call is still recovered, and the statement then
    /// re-declares.
    ///
    /// `false` while a command is busy, since `execute_prepared` refuses to
    /// start another command in that state.
    pub fn reuses_prepared(&self, statement: &PreparedStatement) -> bool {
        !self.command_is_busy()
            && statement
                .id
                .is_some_and(|id| self.prepared_handles.contains_key(&id))
            && !self.recovers_before_send()
    }

    /// The recovery condition of the pre-send connection check
    /// (`check_connection`): recovery allowed, and the connection found dead
    /// the way that check finds it.
    fn recovers_before_send(&self) -> bool {
        self.recovery_allowed() && self.connection_found_dead()
    }

    /// Executes `statement`, transparently recovering the connection and
    /// re-preparing the server handle when it no longer belongs to the live
    /// session.
    ///
    /// Owns the full recovery protocol so callers never juggle raw handle ids or
    /// session epochs:
    ///
    /// 1. Recover the connection if the socket died, and charge the elapsed
    ///    time against the command timeout.
    /// 2. If `statement` holds a handle from the live session, reuse it via
    ///    `sp_execute`.
    /// 3. Otherwise prepare and execute in one round trip via `sp_prepexec`, or
    ///    via `sp_prepexecrpc` for a [`PreparedStatement::procedure`] call; the
    ///    new handle is recorded inside the client, keyed by the statement's
    ///    [`StatementId`], when the `@handle` RETURNVALUE lands during the drain
    ///    — no caller step is required.
    ///
    /// `orphaned` names a statement superseded by a re-prepare/rebind whose
    /// server handle should be released: its drop is piggybacked onto the
    /// `sp_prepexec` `@handle` argument when the handle is still live in this
    /// session, and skipped when the map no longer holds it (a reconnect already
    /// discarded it server-side). The id is cleared from `orphaned` only once a
    /// send is attempted, so callers retain it across reconnect, validation,
    /// parameter-building, and encryption failures, and across a cancellation or
    /// timeout that prevents any send, and can retry its release.
    ///
    /// Returns positioned on the first result; drain rows with
    /// [`next_row`](ResultSet::next_row) / [`advance`](Self::advance).
    pub async fn execute_prepared<'a>(
        &mut self,
        statement: &mut PreparedStatement,
        named_params: Vec<RpcParameter>,
        orphaned: &mut Option<StatementId>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        if self.command_is_busy() {
            return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
        }

        RpcParameter::reject_data_at_exec(named_params.iter())?;
        let opts_in = options.into();
        if let Some(name) = statement.procedure_name() {
            self.current_command_ce_setting = opts_in.column_encryption;
            Self::ensure_procedure_call_supported(self.should_encrypt_parameters(), name)?;
        }

        // Open the command boundary before recovery so a transparent reconnect's
        // login info messages land in this command's buffer; the inner RPC skips
        // its own `begin_command` via `command_started`.
        self.begin_command();

        let mut opts = opts_in;
        let reconnect_elapsed = self.check_and_reconnect(opts.timeout, opts.cancel).await?;
        let budget = Self::deduct_timeout(opts.timeout, reconnect_elapsed);
        opts.timeout = budget.into_timeout()?.seconds();

        // Reuse the statement's handle when the client still holds one; a
        // reconnect clears the map, so an id from a dead session re-prepares.
        match statement
            .id
            .filter(|id| self.prepared_handles.contains_key(id))
        {
            Some(statement_id) => {
                // A procedure's arguments bind by position whatever their names.
                let binding = if statement.procedure.is_some() {
                    ValueBinding::ByOrdinal
                } else {
                    statement.value_binding(&named_params)
                };
                self.execute_sp_execute(statement_id, None, Some(named_params), binding, true, opts)
                    .await
            }
            None => {
                // Reported by `sp_prepexec` whenever the server's prepare `@handle`
                // landed - including on a failed batch, where the plan still
                // exists and must stay releasable (Ex: prepare passed but execute failed).
                let declaration = declared_names(&named_params);
                let mut issued_id = None;
                let result = match statement.procedure.as_deref() {
                    Some(name) => {
                        self.execute_sp_prepexecrpc(
                            name,
                            named_params,
                            &mut issued_id,
                            orphaned,
                            opts,
                        )
                        .await
                    }
                    None => {
                        self.execute_sp_prepexec(
                            statement.sql.clone(),
                            named_params,
                            &mut issued_id,
                            orphaned,
                            true,
                            opts,
                        )
                        .await
                    }
                };
                if let Some(id) = issued_id {
                    statement.materialize(id, declaration);
                }
                result
            }
        }
    }

    /// Executes parameter rows against one prepared statement in a single TDS
    /// RPC request.
    ///
    /// Rows are pulled from `rows` as each RPC is serialized, so callers can
    /// convert application buffers lazily without retaining the complete batch.
    /// The `usize` carried with each row is returned unchanged for result/status
    /// correlation.
    ///
    /// The method recovers once before preparing or sending, reuses one server
    /// handle for every row, and applies one timeout/cancellation budget to the
    /// complete operation. Data-at-execution and Always Encrypted parameters are
    /// rejected; callers must use the scalar execution path for those shapes.
    pub async fn execute_prepared_batch<'a, I>(
        &mut self,
        statement: &mut PreparedStatement,
        rows: I,
        orphaned: &mut Option<StatementId>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<PreparedBatchResult>
    where
        I: IntoIterator<Item = TdsResult<(usize, Vec<RpcParameter>)>>,
    {
        self.execute_prepared_batch_inner(statement, rows, orphaned, options, false)
            .await
    }

    /// Executes the same batched request as `execute_prepared_batch`, but leaves
    /// row-returning results available through `ResultSet` and `advance`.
    /// Completion records are returned incrementally by `take_prepared_batch_results`.
    pub async fn begin_execute_prepared_batch<'a, I>(
        &mut self,
        statement: &mut PreparedStatement,
        rows: I,
        orphaned: &mut Option<StatementId>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<PreparedBatchResult>
    where
        I: IntoIterator<Item = TdsResult<(usize, Vec<RpcParameter>)>>,
    {
        self.execute_prepared_batch_inner(statement, rows, orphaned, options, true)
            .await
    }

    pub(super) async fn execute_prepared_batch_inner<'a, I>(
        &mut self,
        statement: &mut PreparedStatement,
        rows: I,
        orphaned: &mut Option<StatementId>,
        options: impl Into<ExecuteOptions<'a>>,
        preserve_rows: bool,
    ) -> TdsResult<PreparedBatchResult>
    where
        I: IntoIterator<Item = TdsResult<(usize, Vec<RpcParameter>)>>,
    {
        if self.command_is_busy() {
            return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
        }
        if statement.procedure.is_some() {
            return Err(UsageError(
                "Batched prepared execution does not support a prepared procedure call."
                    .to_string(),
            ));
        }

        let mut rows = rows.into_iter().peekable();
        // A row that fails to build is skipped rather than aborting the batch,
        // so the parameter declaration comes from the first row that builds -
        // not from row 0. The caller's iterator has already recorded the ones
        // skipped here, so consuming them loses nothing.
        while matches!(rows.peek(), Some(Err(_))) {
            rows.next();
        }
        let Some(Ok((_, first_params))) = rows.peek() else {
            return Ok(PreparedBatchResult {
                rows: Vec::new(),
                complete: true,
            });
        };
        let mut declaration_params = first_params.clone();
        RpcParameter::reject_data_at_exec(declaration_params.iter())?;
        for (index, parameter) in declaration_params.iter_mut().enumerate() {
            parameter.name = Some(ParameterName::numbered(index + 1)?);
        }
        let mut opts = options.into();
        // Do not start cleanup for an already-cancelled batch.
        if opts
            .cancel
            .is_some_and(|handle| handle.cancel_token.is_cancelled())
        {
            return Err(crate::error::Error::OperationCancelledError(
                "Request was cancelled before starting its prepared batch".to_string(),
            ));
        }
        self.current_command_ce_setting = opts.column_encryption;
        if self.should_encrypt_parameters() {
            return Err(UsageError(
                "Batched prepared execution is not supported with Always Encrypted.".to_string(),
            ));
        }

        self.begin_command();
        let started = Instant::now();
        let reconnect_elapsed = self.check_and_reconnect(opts.timeout, opts.cancel).await?;
        let original_timeout = opts.timeout;
        let mut budget = Self::deduct_timeout(original_timeout, reconnect_elapsed);
        opts.timeout = budget.into_timeout()?.seconds();

        let live_id = statement
            .id
            .filter(|id| self.prepared_handles.contains_key(id));
        let statement_id = match live_id {
            Some(id) => id,
            None => {
                if orphaned.is_some() {
                    self.unprepare_orphan(orphaned, opts.clone()).await?;
                    budget = Self::deduct_timeout(original_timeout, started.elapsed());
                    opts.timeout = budget.into_timeout()?.seconds();
                }

                let declaration = declared_names(&declaration_params);
                let statement_id = self
                    .execute_sp_prepare(
                        statement.sql.clone(),
                        declaration_params,
                        true,
                        opts.clone(),
                    )
                    .await?;
                statement.materialize(statement_id, declaration);
                budget = Self::deduct_timeout(original_timeout, started.elapsed());
                opts.timeout = budget.into_timeout()?.seconds();
                statement_id
            }
        };

        self.execute_sp_execute_batch(statement_id, rows, opts, preserve_rows)
            .await
    }

    /// Streaming counterpart to [`execute_prepared`](Self::execute_prepared) for
    /// statements carrying [`RpcParameter::data_at_exec`] parameters.
    ///
    /// Data-at-execution does not change which procedure runs the statement: the
    /// streamed values are written into the same `sp_prepexec` / `sp_execute`
    /// RPC the statement would have used with materialized values, so a prepared
    /// statement stays prepared and keeps reusing its handle. This mirrors
    /// msodbcsql, which discovers data-at-execution while building the RPC and
    /// parks the half-written request rather than switching procedures.
    ///
    /// Routing matches [`execute_prepared`](Self::execute_prepared): a handle
    /// belonging to the live session is reused via `sp_execute`, otherwise the
    /// statement is prepared and executed in one round trip via `sp_prepexec`.
    /// With no streamed parameters this defers to
    /// [`execute_prepared`](Self::execute_prepared) and reports
    /// [`StreamedParamStatus::Complete`].
    ///
    /// Values are sent and declared in the order given, so a later execute
    /// supplying them in that order binds by ordinal.
    ///
    /// Close each parameter with
    /// [`end_execute_prepared_param`](Self::end_execute_prepared_param), passing
    /// the same statement and orphan slot. `sp_prepexec` carries the orphan in
    /// its by-reference `@handle`; the orphan remains owned by the caller until
    /// the complete message is sent. Only then does the statement receive its
    /// new identity, whose server handle is captured during the response drain.
    /// Cancelling a parked request retains the orphan without issuing an inert
    /// statement identity.
    ///
    /// Reusing a live statement uses `sp_execute`, which has no piggyback slot.
    /// That route releases a separate orphan with `sp_unprepare` first, charging
    /// both operations to the command timeout.
    ///
    /// # Errors
    /// Returns a usage error for invalid streamed parameters, for an already
    /// executing command, or when Always Encrypted is active for this command,
    /// plus orphan-release or transport/serialization errors. A failed release
    /// does not open a new streamed request.
    pub async fn begin_execute_prepared<'a>(
        &mut self,
        statement: &mut PreparedStatement,
        named_params: Vec<RpcParameter>,
        orphaned: &mut Option<StatementId>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StreamedParamStatus> {
        if self.command_is_busy() {
            return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
        }

        let opts = options.into();
        self.current_command_ce_setting = opts.column_encryption;
        self.ensure_force_column_encryption_supported(named_params.iter())?;

        let params = Self::split_and_validate_streamed_params(
            named_params,
            &self.negotiated_settings.database_collation,
        )?;

        if params.trailing.is_empty() {
            let result = self
                .execute_prepared(statement, params.leading, orphaned, opts)
                .await?;
            return Ok(StreamedParamStatus::Complete(result));
        }
        if statement.procedure.is_some() {
            return Err(UsageError(
                "Streamed parameter writes do not support a prepared procedure call.".to_string(),
            ));
        }
        // `execute_prepared` above notes it for the materialized route.
        Self::note_on_error_ignored(opts.on_error);

        if self.should_encrypt_parameters() {
            return Err(UsageError(
                "Streamed PLP parameter writes are not supported with Always Encrypted."
                    .to_string(),
            ));
        }

        let started = Instant::now();
        let (mut timeout_sec, _request_timeout, database_collation) =
            self.prepare_rpc_command(opts.timeout, opts.cancel).await?;

        self.ensure_parameter_features_supported(params.in_order())?;

        if orphaned.is_some_and(|id| !self.prepared_handles.contains_key(&id)) {
            *orphaned = None;
        }
        // A live plan uses sp_execute, whose handle is not a drop slot.
        let live_handle = statement
            .id
            .and_then(|id| self.prepared_handles.get(&id).copied());
        if live_handle.is_some() && orphaned.is_some() {
            self.unprepare_orphan(
                orphaned,
                ExecuteOptions {
                    timeout: timeout_sec,
                    ..opts.clone()
                },
            )
            .await?;
            let remaining = Self::deduct_timeout(opts.timeout, started.elapsed()).into_timeout()?;
            timeout_sec = remaining.seconds();
            self.remaining_request_timeout = remaining.duration();
            self.cancel_handle = opts.cancel.map(CancelHandle::child_handle);
        }

        let live_handle = statement
            .id
            .and_then(|id| self.prepared_handles.get(&id).copied());
        let (rpc, issued_id, declaration) = match live_handle {
            Some(handle) => {
                // `sp_execute` carries the handle plus the parameter values; the
                // prepared plan already declares their types, so there is no
                // `@params` string the streamed entries have to appear in.
                let handle_parameter =
                    RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(handle)));
                let binding = statement.value_binding(params.in_order());
                let rpc = SqlRpc::new(
                    RpcType::ProcId(RpcProcs::Execute),
                    Some(vec![handle_parameter]),
                    Some(params.leading),
                    &database_collation,
                    &self.execution_context,
                )
                .with_value_binding(binding);
                (rpc, None, Box::default())
            }
            None => {
                // The `@params` declaration covers the streamed parameters too,
                // even though their values arrive later.
                let params_list_as_string = params.declaration()?;
                let declaration = declared_names(params.in_order());

                let statement_parameter =
                    RpcParameter::request_text(RequestText::new(statement.sql.clone())?);
                let params_parameter =
                    RpcParameter::request_text(RequestText::new(params_list_as_string)?);
                let handle_parameter = RpcParameter::new(
                    None,
                    StatusFlags::BY_REF_VALUE,
                    SqlType::Int(orphaned.and_then(|id| self.prepared_handles.get(&id).copied())),
                );

                let rpc = SqlRpc::new(
                    RpcType::ProcId(RpcProcs::PrepExec),
                    Some(vec![
                        handle_parameter,
                        params_parameter,
                        statement_parameter,
                    ]),
                    Some(params.leading),
                    &database_collation,
                    &self.execution_context,
                )
                // The declaration lists the values in the order they are sent.
                .with_value_binding(ValueBinding::ByOrdinal);

                // Armed after the RPC is built, so a build failure cannot leave a
                // stale target: the `@handle` RETURNVALUE trailing the result set
                // is recorded under this id during the drain.
                self.pending_prepared_param_encryption = None;
                let issued_id = self.issue_statement_id();
                self.pending_capture = Some(issued_id);
                (rpc, Some(issued_id), declaration)
            }
        };

        // A serialization failure in here aborts the streamed write, which also
        // disarms the capture armed above.
        let status = self
            .start_streamed_rpc(
                rpc,
                params.trailing,
                timeout_sec,
                opts.cancel,
                database_collation,
            )
            .await?;

        if let StreamedWriteState::Active(ctx) = &mut self.streamed_write_state {
            ctx.prepared = Some(StreamedPreparedContext {
                issued_id,
                declaration,
                orphaned: *orphaned,
            });
        }
        Ok(status)
    }

    /// Issues the next unique [`StatementId`] for a managed prepared statement.
    pub(super) fn issue_statement_id(&mut self) -> StatementId {
        let id = StatementId(self.next_statement_id);
        // Exhausting u64 (~1.8e19 prepares on one connection) is unreachable, so
        // wrap rather than branch; the insert-site debug_assert catches the
        // impossible id-0 collision in tests.
        self.next_statement_id = self.next_statement_id.wrapping_add(1);
        id
    }

    /// Releases a managed prepared statement's server handle via `sp_unprepare`.
    ///
    /// Recovers a dead connection first (charging the elapsed time against the
    /// command budget), then releases the handle only if the client still holds
    /// one for `statement_id` in the live session. A statement whose handle is
    /// absent — never materialized, or dropped when a reconnect cleared the map —
    /// is already gone server-side, so it is skipped with no RPC. This mirrors
    /// msodbcsql's `DropPrepHandle`, which recovers via `GetBatchCtxOrRecover`
    /// and sends `sp_unprepare` only when the statement's connection id still
    /// matches the recovered connection. Take the id with
    /// [`PreparedStatement::take_id`] once the statement is done.
    /// Keep that id if this call fails before sending; retrying it is safe,
    /// since a previously attempted release has already removed its map entry.
    pub async fn unprepare<'a>(
        &mut self,
        statement_id: StatementId,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        if self.command_is_busy() {
            return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
        }

        // Open the command boundary before recovery so a transparent reconnect's
        // login info messages land in this command's buffer; the inner RPC skips
        // its own `begin_command` via `command_started`.
        self.begin_command();

        let mut opts = options.into();
        let reconnect_elapsed = self.check_and_reconnect(opts.timeout, opts.cancel).await?;
        let budget = Self::deduct_timeout(opts.timeout, reconnect_elapsed);
        // Absent handle (never materialized, or a reconnect cleared the map):
        // already gone server-side, skip with no RPC — including the timeout
        // check below, since releasing nothing cannot time out.
        if !self.prepared_handles.contains_key(&statement_id) {
            return Ok(());
        }
        opts.timeout = budget.into_timeout()?.seconds();
        self.execute_sp_unprepare(statement_id, true, opts).await
    }

    /// Prepares and executes a parameterized statement in a single round-trip
    /// via `sp_prepexec`, combining
    /// [`execute_sp_prepare()`](Self::execute_sp_prepare) and
    /// [`execute_sp_execute()`](Self::execute_sp_execute).
    ///
    /// The `@handle` RETURNVALUE trails the result set, so it is captured during
    /// the push_return_values and recorded under the issued [`StatementId`]; the statement
    /// becomes reusable via `sp_execute` once drained. Rows are read with
    /// [`read_row()`](Self::read_row).
    ///
    /// A low-level wire call - prefer the managed
    /// [`execute_prepared`](Self::execute_prepared) /
    /// [`unprepare`](Self::unprepare) API.
    ///
    /// # Parameters
    ///
    /// - `named_params` - the statement's parameters. Unlike `sp_prepare`,
    ///   their values are sent and executed, not just declared.
    ///
    /// - `statement_id` - **out**: the id this call issues. Set whenever the
    ///   server allocated a plan, which is not the same as "the batch
    ///   succeeded":
    ///   - success - always set (the `@handle` may still be in flight);
    ///   - error *with* a `@handle` (e.g. Prepare passed but execute failed)
    ///     - set, so the caller can reuse or [`unprepare`](Self::unprepare) it;
    ///   - error *without* one (compile failure, or the stream broke first) -
    ///     left untouched, leaving the statement unmaterialized.
    ///
    /// - `orphan` - **in/out**: a statement whose prepared handle is to be
    ///   released, piggybacked onto this prepexec.
    ///   `Some(id)` sends its handle as the by-reference `@handle`
    ///   input so the server drops that plan while preparing the new one,
    ///   saving a separate `sp_unprepare` round trip; `None`, or an id with
    ///   no live handle, sends NULL and prepares fresh. On return it reports
    ///   ownership: still `Some`, with its handle and parameter-encryption
    ///   metadata still cached, if no send was attempted - the call failed
    ///   while building the request, or was cancelled or timed out before the
    ///   first packet - so the caller may retry the release. It is `None` once
    ///   a send was attempted, including when this future is dropped mid-send:
    ///   the server may have consumed the drop even if the call then fails.
    ///
    /// - `command_started` - `true` when the caller already opened the command
    ///   boundary via `begin_command` (as
    ///   [`execute_prepared`](Self::execute_prepared) does before recovering, so
    ///   the reconnect's info messages survive); `false` opens it here.
    ///
    /// Both handle decisions match msodbcsql, which keys them on whether it
    /// holds a handle rather than on the batch's return code.
    ///
    /// # Recovery
    ///
    /// Never reconnects - the caller recovers once up front, as
    /// [`execute_prepared`](Self::execute_prepared) does. Staleness needs no
    /// caller check: a reconnect clears `prepared_handles`, so an `orphan` from
    /// the dead session resolves to no handle and its drop is skipped.
    #[instrument(skip(self, named_params, options), level = "info")]
    pub(super) async fn execute_sp_prepexec<'a>(
        &mut self,
        sql: String,
        mut named_params: Vec<RpcParameter>,
        statement_id: &mut Option<StatementId>,
        orphan: &mut Option<StatementId>,
        command_started: bool,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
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
            column_encryption,
            on_error,
        } = options.into();
        Self::note_on_error_ignored(on_error);
        self.current_command_ce_setting = column_encryption;

        // Store timeout and cancel handle for this operation
        let budget = Self::deduct_timeout(timeout_sec, Duration::ZERO);
        let resolved = budget.into_timeout()?;
        let timeout_sec = resolved.seconds();
        let request_timeout = resolved.duration();
        self.remaining_request_timeout = request_timeout;
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());

        self.transport.reset_reader();

        let database_collation = self.negotiated_settings.database_collation;

        // The capture target is armed just before the send below so a failure
        // while building the RPC cannot leave it set.
        self.pending_prepared_param_encryption = None;
        self.pending_capture = None;

        // Build the comma separated list of parameters
        let mut params_list_as_string = String::new();

        build_parameter_list_string(&named_params, &mut params_list_as_string)?;
        let statement = RequestText::new(sql)?;
        let declaration = RequestText::new(params_list_as_string)?;

        // Always Encrypted: sp_prepexec prepares and executes in one round-trip,
        // so — like sp_executesql — it runs `sp_describe_parameter_encryption`
        // against the statement and encrypts flagged parameters in place before
        // sending the real RPC. The `@params` declaration keeps each parameter's
        // original type; only the value is replaced with ciphertext plus cipher
        // metadata.
        self.ensure_parameter_features_supported(named_params.iter())?;
        if self.should_encrypt_parameters() && !named_params.is_empty() {
            self.pending_prepared_param_encryption = Some(
                self.encrypt_parameters(
                    statement.as_str(),
                    declaration.as_str(),
                    &mut named_params,
                    timeout_sec,
                    cancel_handle,
                )
                .await?,
            );
            // The describe round-trip closes its own batch and clears the
            // per-operation timeout/cancel state; restore it for the real RPC.
            self.remaining_request_timeout = request_timeout;
            self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());
            self.transport.reset_reader();
        }

        let statement_parameter = RpcParameter::request_text(statement);
        let params_parameter = RpcParameter::request_text(declaration);

        // The by-reference `@handle`: NULL input prepares fresh; a `Some(h)`
        // input tells the server to drop prepared statement `h` before
        // preparing. The new handle comes back as the `@handle` RETURNVALUE captured during drain.
        // The orphan and its entries stay with the caller until a send is
        // attempted; only then may the server have consumed the piggybacked drop.
        if orphan.is_some_and(|id| !self.prepared_handles.contains_key(&id)) {
            *orphan = None;
        }
        let drop_handle = orphan.and_then(|id| self.prepared_handles.get(&id).copied());
        let handle_value = SqlType::Int(drop_handle);

        let handle_parameter = RpcParameter::new(None, StatusFlags::BY_REF_VALUE, handle_value);

        // Create the parameter list for positional parameters of sp_prepexec.
        let positional_parameters_list =
            vec![handle_parameter, params_parameter, statement_parameter];
        let positional_parameters = Some(positional_parameters_list);

        // Build the RPC request.
        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::PrepExec),
            positional_parameters,
            Some(named_params),
            &database_collation,
            &self.execution_context,
        )
        // `@params` is built from `named_params` in this order.
        .with_value_binding(ValueBinding::ByOrdinal);
        self.output_names_by_ordinal = rpc.output_names_by_ordinal(std::iter::empty());

        // Armed here, not earlier: the AE describe round-trip above emits its own
        // RETURNVALUEs, and a build failure must not leave a stale target.
        let issued_id = self.issue_statement_id();
        self.pending_capture = Some(issued_id);

        // Taken before serializing: `serialize` is pending only after a send was
        // attempted, so a future dropped mid-send leaves the drop consumed.
        let released = orphan.take().map(|id| {
            (
                id,
                self.prepared_handles.remove(&id),
                self.prepared_param_encryption.remove(&id),
            )
        });
        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        let serialize_result = rpc.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        drop(rpc);
        if !message.send_attempted()
            && let Some((orphan_id, handle, encryption)) = released
        {
            *orphan = Some(orphan_id);
            if let Some(handle) = handle {
                self.prepared_handles.insert(orphan_id, handle);
            }
            if let Some(encryption) = encryption {
                self.prepared_param_encryption.insert(orphan_id, encryption);
            }
        }
        if let Err(e) = self.finish_send(serialize_result, message).await {
            self.report_issued_id(issued_id, statement_id);
            return Err(e);
        }

        let boundary = match self.advance_to_result_boundary().await {
            Ok(boundary) => boundary,
            Err(e) => {
                self.abort_pending_prepare_capture();
                self.report_issued_id(issued_id, statement_id);
                return Err(e);
            }
        };
        // The handle may still be in flight (it follows the result set), so the id
        // is always reported here.
        *statement_id = Some(issued_id);
        Ok(self.apply_result_boundary(boundary))
    }

    /// Rejects a prepared procedure call this client cannot send, before any
    /// command state changes.
    ///
    /// `sp_prepexecrpc` takes the procedure name as a bounded `nvarchar(4000)`,
    /// as msodbcsql sends it (`sqlccmd.cpp` `PrepareExecutePrepExecRPC`,
    /// `SQL_PREC_BIGCHARBINARY`). Always Encrypted would need the procedure's
    /// parameters described first, which this route does not do.
    pub(super) fn ensure_procedure_call_supported(encrypt: bool, name: &str) -> TdsResult<()> {
        if encrypt {
            return Err(UsageError(
                "A prepared procedure call is not supported with Always Encrypted.".to_string(),
            ));
        }
        if name.is_empty() || name.encode_utf16().count() > PROCEDURE_NAME_MAX_CHARS {
            return Err(UsageError(format!(
                "A prepared procedure name must be 1 to {PROCEDURE_NAME_MAX_CHARS} UTF-16 code units."
            )));
        }
        Ok(())
    }

    /// Prepares and executes one call of stored procedure `name` in a single
    /// round trip through `sp_prepexecrpc`.
    ///
    /// Sent by its [MS-TDS] 2.2.6.6 procedure id (`Sp_PrepExecRpc = 14`), not
    /// by name: SQL Server then reports the called procedure's `RETURN` value
    /// in RETURNSTATUS, which it does not when `sp_prepexecrpc` is called by
    /// name (see `docs/protocols/spec-ambiguities.md`). The arguments are
    /// `@handle INT OUTPUT`, the procedure name, then the procedure's own
    /// arguments by position, as msodbcsql sends them. The server returns
    /// `@handle` as RETURNVALUE ordinal 0 (NULL when no plan was created) and
    /// each output argument unnamed at its RPC ordinal, two past its position.
    ///
    /// `statement_id`, `orphan` and the handle capture behave exactly as in
    /// [`execute_sp_prepexec`](Self::execute_sp_prepexec): the orphan's handle
    /// rides in `@handle`, and the server drops it whether or not the call
    /// then succeeds.
    #[instrument(skip(self, named_params, options), level = "info")]
    pub(super) async fn execute_sp_prepexecrpc<'a>(
        &mut self,
        name: &str,
        named_params: Vec<RpcParameter>,
        statement_id: &mut Option<StatementId>,
        orphan: &mut Option<StatementId>,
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

        let budget = Self::deduct_timeout(timeout_sec, Duration::ZERO);
        let resolved = budget.into_timeout()?;
        let timeout_sec = resolved.seconds();
        self.remaining_request_timeout = resolved.duration();
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());

        self.transport.reset_reader();

        self.pending_prepared_param_encryption = None;
        self.pending_capture = None;
        self.ensure_parameter_features_supported(named_params.iter())?;
        Self::ensure_procedure_call_supported(self.should_encrypt_parameters(), name)?;

        let database_collation = self.negotiated_settings.database_collation;

        if orphan.is_some_and(|id| !self.prepared_handles.contains_key(&id)) {
            *orphan = None;
        }
        let drop_handle = orphan.and_then(|id| self.prepared_handles.get(&id).copied());
        let handle_parameter =
            RpcParameter::new(None, StatusFlags::BY_REF_VALUE, SqlType::Int(drop_handle));
        let name_parameter = RpcParameter::new(
            None,
            StatusFlags::NONE,
            SqlType::NVarchar(
                Some(crate::datatypes::sql_string::SqlString::from_utf8_string(
                    name.to_string(),
                )),
                PROCEDURE_NAME_MAX_CHARS as u16,
            ),
        );

        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::PrepExecRpc),
            Some(vec![handle_parameter, name_parameter]),
            Some(named_params),
            &database_collation,
            &self.execution_context,
        )
        .with_value_binding(ValueBinding::ByOrdinal);
        self.output_names_by_ordinal = rpc.output_names_by_ordinal(std::iter::empty());

        let issued_id = self.issue_statement_id();
        self.pending_capture = Some(issued_id);

        // Taken before serializing, as in `execute_sp_prepexec`.
        let released = orphan.take().map(|id| {
            (
                id,
                self.prepared_handles.remove(&id),
                self.prepared_param_encryption.remove(&id),
            )
        });
        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        let serialize_result = rpc.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        drop(rpc);
        if !message.send_attempted()
            && let Some((orphan_id, handle, encryption)) = released
        {
            *orphan = Some(orphan_id);
            if let Some(handle) = handle {
                self.prepared_handles.insert(orphan_id, handle);
            }
            if let Some(encryption) = encryption {
                self.prepared_param_encryption.insert(orphan_id, encryption);
            }
        }
        if let Err(e) = self.finish_send(serialize_result, message).await {
            self.report_issued_id(issued_id, statement_id);
            return Err(e);
        }

        let boundary = match self.advance_to_result_boundary().await {
            Ok(boundary) => boundary,
            Err(e) => {
                self.abort_pending_prepare_capture();
                self.report_issued_id(issued_id, statement_id);
                return Err(e);
            }
        };
        *statement_id = Some(issued_id);
        Ok(self.apply_result_boundary(boundary))
    }

    /// Reports `issued_id` to the caller only if the server's `@handle` actually
    /// arrived.
    ///
    /// Call this after aborting the capture, so no later token can land: the map
    /// lookup is then a final answer to "did we get a prepared plan?". Reporting an id
    /// with no handle behind it would leave the statement claiming to be
    /// prepared when nothing was.
    pub(super) fn report_issued_id(&self, issued_id: StatementId, out: &mut Option<StatementId>) {
        if self.prepared_handles.contains_key(&issued_id) {
            *out = Some(issued_id);
        }
    }

    /// Executes a previously prepared statement by handle via `sp_execute`.
    ///
    /// Re-uses the execution plan from an earlier
    /// [`execute_sp_prepare()`](Self::execute_sp_prepare) or
    /// [`execute_sp_prepexec()`](Self::execute_sp_prepexec) call.
    /// Supply fresh parameter values through `positional_parameters` and/or
    /// `named_parameters`.
    ///
    /// # Recovery
    ///
    /// This method never reconnects; callers that need it recover once with
    /// [`check_and_reconnect`](Self::check_and_reconnect) first, as
    /// [`execute_prepared`](Self::execute_prepared) does. Staleness needs no
    /// caller check: a reconnect clears `prepared_handles`, so `statement_id`
    /// either resolves to a handle belonging to the live session or the call
    /// fails before reaching the wire.
    /// A low-level wire call with caller-owned recovery — prefer the
    /// managed [`execute_prepared`](Self::execute_prepared) / [`unprepare`](Self::unprepare) API.
    ///
    /// `command_started`: `true` when the caller already opened the command
    /// boundary via `begin_command` (as `execute_prepared` does before recovery,
    /// so the reconnect's info messages survive); `false` opens it here. It does
    /// not affect recovery — this method never reconnects.
    #[instrument(
        skip(self, positional_parameters, named_parameters, options),
        level = "info"
    )]
    pub(super) async fn execute_sp_execute<'a>(
        &mut self,
        statement_id: StatementId,
        mut positional_parameters: Option<Vec<RpcParameter>>,
        mut named_parameters: Option<Vec<RpcParameter>>,
        value_binding: ValueBinding,
        command_started: bool,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let Some(handle) = self.prepared_handles.get(&statement_id).copied() else {
            return Err(UsageError(
                "Cannot execute. Given prepared statement is not materialized on this connection"
                    .to_string(),
            ));
        };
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
            column_encryption,
            on_error,
        } = options.into();
        Self::note_on_error_ignored(on_error);
        self.current_command_ce_setting = column_encryption;

        // Store timeout and cancel handle for this operation
        let budget = Self::deduct_timeout(timeout_sec, Duration::ZERO);
        let resolved = budget.into_timeout()?;
        let timeout_sec = resolved.seconds();
        let request_timeout = resolved.duration();
        self.remaining_request_timeout = request_timeout;
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());

        self.transport.reset_reader();

        // Always Encrypted: encrypt the supplied parameter values in place using
        // the metadata captured when the statement was prepared, then send the
        // real RPC. sp_execute never describes — the metadata must already have
        // been cached by execute_sp_prepare on this connection.
        self.ensure_parameter_features_supported(
            positional_parameters
                .iter()
                .flatten()
                .chain(named_parameters.iter().flatten()),
        )?;
        if self.should_encrypt_parameters()
            && (positional_parameters
                .as_ref()
                .is_some_and(|p| !p.is_empty())
                || named_parameters.as_ref().is_some_and(|p| !p.is_empty()))
        {
            let (providers, cek_cache, trusted_key_paths) = self.cloned_ce_key_material()?;
            let describe = self
                .prepared_param_encryption
                .get(&statement_id)
                .cloned()
                .ok_or_else(|| {
                    crate::error::Error::ColumnEncryptionError(format!(
                        "Prepared statement handle {handle} has no Always Encrypted parameter \
                         metadata; prepare it with execute_sp_prepare on this connection before \
                         executing with parameters"
                    ))
                })?;
            // Encrypt positional and named parameters together in one pass so a
            // describe entry that lives in the other list is not misreported as
            // "not supplied".
            let mut param_refs: Vec<&mut RpcParameter> = Vec::new();
            if let Some(params) = positional_parameters.as_mut() {
                param_refs.extend(params.iter_mut());
            }
            if let Some(params) = named_parameters.as_mut() {
                param_refs.extend(params.iter_mut());
            }
            let database_collation = self.negotiated_settings.database_collation;
            Self::apply_parameter_encryption(
                &describe,
                &providers,
                &cek_cache,
                &mut param_refs,
                &mut self.output_param_ceks,
                &trusted_key_paths,
                &database_collation,
            )
            .await?;
        }

        let database_collation = self.negotiated_settings.database_collation;

        let handle_value = SqlType::Int(Some(handle));
        let handle_parameter = RpcParameter::new(None, StatusFlags::NONE, handle_value);

        // Create the parameter list for positional parameters of sp_execute.
        let mut all_positional_parameters = vec![handle_parameter];

        if let Some(mut params) = positional_parameters {
            all_positional_parameters.append(&mut params);
        }
        let all_positional_parameters = Some(all_positional_parameters);

        // Build the RPC request.
        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::Execute),
            all_positional_parameters,
            named_parameters,
            &database_collation,
            &self.execution_context,
        )
        .with_value_binding(value_binding);
        self.output_names_by_ordinal = rpc.output_names_by_ordinal(std::iter::empty());

        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        let serialize_result = rpc.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        drop(rpc);
        self.finish_send(serialize_result, message).await?;

        self.position_on_first_result().await
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn execute_sp_prepare_for_test<'a>(
        &mut self,
        sql: String,
        named_params: Vec<RpcParameter>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementId> {
        self.execute_sp_prepare(sql, named_params, false, options)
            .await
    }

    /// Records `handle` under a fresh id without a round-trip, so wire-protocol
    /// tests can drive the sp_* RPCs with a handle the server never issued (or
    /// issued to a session that has since died).
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn register_prepared_handle_for_test(&mut self, handle: i32) -> StatementId {
        let statement_id = self.issue_statement_id();
        self.prepared_handles.insert(statement_id, handle);
        statement_id
    }

    /// Applies `collation` as a database-collation `ENVCHANGE` would,
    /// including the sticky case-sensitivity flag.
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn set_database_collation_for_test(&mut self, collation: SqlCollation) {
        self.negotiated_settings.apply_database_collation(collation);
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn execute_sp_unprepare_for_test<'a>(
        &mut self,
        statement_id: StatementId,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        self.execute_sp_unprepare(statement_id, false, options)
            .await
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn execute_sp_prepexec_for_test<'a>(
        &mut self,
        sql: String,
        named_params: Vec<RpcParameter>,
        orphan: &mut Option<StatementId>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<(StatementId, StatementResult)> {
        let mut issued_id = None;
        let result = self
            .execute_sp_prepexec(sql, named_params, &mut issued_id, orphan, false, options)
            .await?;
        Ok((
            issued_id.expect("a successful sp_prepexec always reports its id"),
            result,
        ))
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn execute_sp_execute_for_test<'a>(
        &mut self,
        statement_id: StatementId,
        positional_parameters: Option<Vec<RpcParameter>>,
        named_parameters: Option<Vec<RpcParameter>>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        self.execute_sp_execute(
            statement_id,
            positional_parameters,
            named_parameters,
            ValueBinding::ByName,
            false,
            options,
        )
        .await
    }
}
