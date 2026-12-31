// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

impl TdsClient {
    /// Starts a parameterized `sp_executesql` whose MAX parameter values are
    /// supplied later, in chunks (data-at-execution).
    ///
    /// This is the additive streaming counterpart to
    /// [`TdsClient::execute_sp_executesql`]. Existing materialized-parameter
    /// callers should continue using that method; this method is for
    /// [`RpcParameter::data_at_exec`] parameters and for table-valued
    /// parameters built with [`RpcParameter::data_at_exec_table`], whose rows
    /// are written with [`TdsClient::write_streamed_tvp_cells`].
    ///
    /// Supported streamed types are listed by [`StreamedSqlType`]. Chunks are
    /// raw wire bytes, so the caller owns the encoding: `nvarchar(max)` chunks
    /// must be UTF-16LE, and `varchar(max)`/`varbinary(max)` chunks their
    /// corresponding single-byte/binary representation. XML's required BOM is
    /// the only normalization performed here. A zero-length stream is a present
    /// empty value; use [`TdsClient::write_streamed_null`] for SQL `NULL`.
    ///
    /// The method returns [`StreamedParamStatus::NeedData`] after the RPC
    /// prefix is parked. Supply zero or more chunks and call
    /// [`TdsClient::end_streamed_param`]. When all parameters are complete,
    /// the final server result is returned as
    /// [`StreamedParamStatus::Complete`].
    ///
    /// Values are sent and declared in the order given; materialized values
    /// after a streamed one are written when it closes.
    ///
    /// Streamed parameters must be named and must use one of the
    /// [`StreamedSqlType`] variants or be a streamed table. Streaming is not
    /// supported when Always
    /// Encrypted is active. Chunk bytes must use the representation required by
    /// the selected variant: XML is UTF-16LE (a BOM is optional and the client
    /// ensures exactly one) and UDT is the opaque CLR-serialized payload.
    ///
    /// # Errors
    /// Returns a usage error for invalid streamed parameters or an active
    /// command, and returns transport/serialization errors from the request.
    pub async fn begin_sp_executesql<'a>(
        &mut self,
        sql: String,
        named_params: Vec<RpcParameter>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StreamedParamStatus> {
        let ExecuteOptions {
            timeout: timeout_sec,
            cancel: cancel_handle,
            column_encryption,
            on_error,
        } = options.into();
        Self::note_on_error_ignored(on_error);

        if self.command_is_busy() {
            return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
        }

        self.current_command_ce_setting = column_encryption;

        self.ensure_force_column_encryption_supported(named_params.iter())?;

        let params = Self::split_and_validate_streamed_params(
            named_params,
            &self.negotiated_settings.database_collation,
        )?;

        if params.trailing.is_empty() {
            let result = self
                .execute_sp_executesql(
                    sql,
                    params.leading,
                    ExecuteOptions {
                        timeout: timeout_sec,
                        cancel: cancel_handle,
                        column_encryption,
                        on_error: BatchErrorMode::Abort,
                    },
                )
                .await?;
            return Ok(StreamedParamStatus::Complete(result));
        }

        if self.should_encrypt_parameters() {
            return Err(UsageError(
                "Streamed PLP parameter writes are not supported with Always Encrypted."
                    .to_string(),
            ));
        }

        let params_list_as_string = params.declaration()?;
        let statement = RequestText::new(sql)?;
        let declaration = RequestText::new(params_list_as_string)?;

        let (timeout_sec, _request_timeout, database_collation) =
            self.prepare_rpc_command(timeout_sec, cancel_handle).await?;
        self.ensure_parameter_features_supported(params.in_order())?;
        let rpc = self.build_sp_executesql_rpc(
            statement,
            declaration,
            params.leading,
            &database_collation,
        );

        self.start_streamed_rpc(
            rpc,
            params.trailing,
            timeout_sec,
            cancel_handle,
            database_collation,
        )
        .await
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn execute_sp_execute_batch_for_test<I>(
        &mut self,
        statement_id: StatementId,
        rows: I,
    ) -> TdsResult<PreparedBatchResult>
    where
        I: IntoIterator<Item = TdsResult<(usize, Vec<RpcParameter>)>>,
    {
        self.begin_command();
        self.execute_sp_execute_batch(statement_id, rows, ExecuteOptions::default(), false)
            .await
    }

    /// Opens the command boundary, recovers a dead connection, and resolves the
    /// per-command timeout/cancel state for an RPC the caller is about to build.
    /// Shared by the `sp_executesql`, `sp_prepexec` and `sp_execute` streamed and
    /// materialized entry points.
    pub(super) async fn prepare_rpc_command(
        &mut self,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<(Option<u32>, Option<Duration>, SqlCollation)> {
        self.begin_command();
        let reconnect_elapsed = self.check_and_reconnect(timeout_sec, cancel_handle).await?;
        let budget = Self::deduct_timeout(timeout_sec, reconnect_elapsed);
        let resolved = budget.into_timeout()?;
        let timeout_sec = resolved.seconds();
        let request_timeout = resolved.duration();

        self.remaining_request_timeout = request_timeout;
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());
        self.transport.reset_reader();

        Ok((
            timeout_sec,
            request_timeout,
            self.negotiated_settings.database_collation,
        ))
    }

    pub(super) fn build_sp_executesql_rpc<'a>(
        &self,
        statement: RequestText,
        declaration: RequestText,
        named_params: Vec<RpcParameter>,
        database_collation: &'a SqlCollation,
    ) -> SqlRpc<'a> {
        let positional_parameters = Some(vec![
            RpcParameter::request_text(statement),
            RpcParameter::request_text(declaration),
        ]);

        SqlRpc::new(
            RpcType::ProcId(RpcProcs::ExecuteSql),
            positional_parameters,
            Some(named_params),
            database_collation,
            &self.execution_context,
        )
        // `@params` is built from `named_params` in this order.
        .with_value_binding(ValueBinding::ByOrdinal)
    }

    /// Splits the values at the first data-at-execution one and validates the
    /// rest up front: they are written on later calls, after earlier packets
    /// may have left. `serialize_prefix` validates the prefix.
    pub(super) fn split_and_validate_streamed_params(
        named_params: Vec<RpcParameter>,
        db_collation: &SqlCollation,
    ) -> TdsResult<StreamedParams> {
        let mut named_params = named_params.into_iter();
        let mut leading = Vec::new();
        let mut trailing = std::collections::VecDeque::new();
        for param in named_params.by_ref() {
            if param.is_data_at_exec() {
                trailing.push_back(param);
                break;
            }
            leading.push(param);
        }
        trailing.extend(named_params);

        for param in &trailing {
            let streamed = param.is_data_at_exec();
            if param.name.is_none() {
                return Err(UsageError(
                    if streamed {
                        "Streamed parameters must be named."
                    } else {
                        "Named RPC parameters must have a name."
                    }
                    .to_string(),
                ));
            }
            param.validate_named_before_send(db_collation)?;
            if streamed {
                param.validate_streamed_configuration()?;
            }
        }

        if trailing
            .front()
            .is_some_and(RpcParameter::is_deferred_data_at_exec)
        {
            return Err(UsageError(
                "The first data-at-execution parameter cannot be deferred.".to_string(),
            ));
        }

        Ok(StreamedParams { leading, trailing })
    }

    /// Sends the RPC prefix plus the first streamed parameter's header, then
    /// parks the half-written message so the caller can supply chunks.
    pub(super) async fn start_streamed_rpc(
        &mut self,
        rpc: SqlRpc<'_>,
        mut pending: std::collections::VecDeque<RpcParameter>,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
        database_collation: SqlCollation,
    ) -> TdsResult<StreamedParamStatus> {
        self.output_names_by_ordinal = rpc.output_names_by_ordinal(&pending);
        let first = pending
            .pop_front()
            .expect("a streamed RPC starts its trailing values with a streamed one");
        debug_assert!(first.is_data_at_exec());
        let first_name = first
            .name
            .clone()
            .expect("streamed parameter names validated above");
        let xml_bom_state = StreamedXmlBomState::for_param(&first);
        let value_binding = rpc.value_binding();

        let mut packet_writer =
            rpc.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        // A streamed sequence spans several calls and never reaches
        // `finish_send`, whose assignment is what resets this for an ordinary
        // request. Clear it here so the sequence starts from a clean verdict and
        // every later site can OR into it.
        self.code_page_conversion_loss = false;
        // Write the RPC prefix (headers, proc, positional + materialized named
        // params) then the first streamed parameter's header. The data-at-exec
        // branch of `serialize` writes name + status + TYPE_INFO and stops before
        // the value. The PLP opener is written lazily with the first chunk so the
        // parameter can still resolve to NULL.
        let serialization_result = async {
            rpc.serialize_prefix(&mut packet_writer).await?;
            first
                .serialize(
                    &mut packet_writer,
                    &database_collation,
                    value_binding == ValueBinding::ByOrdinal,
                    &GenericEncoder::new(),
                )
                .await
        }
        .await;
        let message = packet_writer.suspend();
        if let Err(error) = serialization_result {
            drop(rpc);
            // The prefix runs every materialized parameter through the same
            // checks as the non-streamed sites, so this is retractable rather
            // than a reason to discard the connection.
            self.retract_partial_request(message).await;
            return Err(error);
        }

        self.streamed_write_state = StreamedWriteState::Active(Box::new(StreamedWriteContext {
            message,
            pending,
            db_collation: database_collation,
            value_binding,
            value_opened: false,
            xml_bom_state,
            null_signaled: false,
            timeout_sec,
            prepared: None,
            table: streamed_tvp::StreamedTableCursor::open(first),
            awaiting_deferred: false,
        }));

        Ok(StreamedParamStatus::NeedData {
            param_name: first_name,
        })
    }

    /// Appends one value chunk to the streamed parameter currently open for
    /// data. Call zero or more times between
    /// a [`StreamedParamStatus::NeedData`] from
    /// [`begin_sp_executesql`](Self::begin_sp_executesql) (or
    /// [`end_streamed_param`](Self::end_streamed_param)) and the matching
    /// [`end_streamed_param`](Self::end_streamed_param).
    /// Prepared streams use
    /// [`end_execute_prepared_param`](Self::end_execute_prepared_param) instead.
    ///
    /// The bytes are written verbatim except that XML chunks must be UTF-16LE
    /// and are normalized to start with exactly one BOM. UDT chunks must contain
    /// the opaque CLR-serialized payload.
    ///
    /// Empty chunks are ignored: a zero-length PLP chunk header is the value
    /// terminator, so it must never be emitted mid-value.
    ///
    /// Inside a streamed table, chunks go to the cell opened by
    /// [`begin_streamed_tvp_cell`](Self::begin_streamed_tvp_cell).
    ///
    /// # Errors
    /// Returns a usage error if no streamed parameter is currently open, if a
    /// streamed table has no cell open, if a deferred parameter is awaiting
    /// its materialized value, if the
    /// parameter was already marked NULL via
    /// [`write_streamed_null`](Self::write_streamed_null), or if `chunk` is longer
    /// than [`u32::MAX`] bytes (the PLP chunk-length field is 32-bit).
    pub async fn write_streamed_chunk(&mut self, chunk: &[u8]) -> TdsResult<()> {
        if matches!(self.streamed_write_state, StreamedWriteState::Idle) {
            return Err(UsageError(
                "write_streamed_chunk called with no active streamed parameter.".to_string(),
            ));
        }
        if matches!(&self.streamed_write_state, StreamedWriteState::Active(ctx) if ctx.awaiting_deferred)
        {
            return Err(UsageError(
                "write_streamed_chunk cannot write to a deferred parameter.".to_string(),
            ));
        }
        if self.streamed_table_without_open_cell() {
            return Err(UsageError(
                "write_streamed_chunk requires an open table-valued parameter cell; call \
                 begin_streamed_tvp_cell first."
                    .to_string(),
            ));
        }
        if chunk.len() > u32::MAX as usize {
            return Err(UsageError(format!(
                "Streamed PLP chunk length {} exceeds the maximum chunk size of {} bytes.",
                chunk.len(),
                u32::MAX
            )));
        }

        let ctx = match std::mem::replace(&mut self.streamed_write_state, StreamedWriteState::Idle)
        {
            StreamedWriteState::Active(ctx) => ctx,
            StreamedWriteState::Idle => {
                return Err(UsageError(
                    "write_streamed_chunk called with no active streamed parameter.".to_string(),
                ));
            }
        };
        let StreamedWriteContext {
            message,
            pending,
            db_collation,
            value_binding,
            value_opened,
            mut xml_bom_state,
            null_signaled,
            timeout_sec,
            prepared,
            table,
            awaiting_deferred,
        } = *ctx;
        self.remaining_request_timeout = timeout_sec.map(|s| Duration::from_secs(u64::from(s)));

        // A parameter already signalled NULL cannot carry data. Re-park the
        // (still-clean) message and reject; this is a caller sequencing error,
        // not a wire failure, so the stream stays usable. Checked before the
        // empty-chunk short-circuit below so `write_streamed_chunk(&[])` after
        // `write_streamed_null()` still errors instead of silently succeeding.
        if null_signaled {
            self.streamed_write_state =
                StreamedWriteState::Active(Box::new(StreamedWriteContext {
                    message,
                    pending,
                    db_collation,
                    value_binding,
                    value_opened,
                    xml_bom_state,
                    null_signaled,
                    timeout_sec,
                    prepared,
                    table,
                    awaiting_deferred,
                }));
            return Err(UsageError(
                "write_streamed_chunk called after the parameter was marked NULL.".to_string(),
            ));
        }

        // Empty chunks are ignored: a zero-length PLP chunk header is the value
        // terminator, so it must never be emitted mid-value. Re-park the
        // (unchanged) message so a later chunk or the terminator continues
        // from the same point.
        if chunk.is_empty() {
            self.streamed_write_state =
                StreamedWriteState::Active(Box::new(StreamedWriteContext {
                    message,
                    pending,
                    db_collation,
                    value_binding,
                    value_opened,
                    xml_bom_state,
                    null_signaled,
                    timeout_sec,
                    prepared,
                    table,
                    awaiting_deferred,
                }));
            return Ok(());
        }

        let mut xml_prefix_len = 0;
        let mut xml_had_bom = false;
        if let StreamedXmlBomState::Pending { prefix, len } = &mut xml_bom_state {
            let prefix_len = usize::from(*len);
            let take = if prefix_len == 0 && chunk.len() > 1 {
                2u8
            } else {
                1u8
            };
            *len += take;
            xml_prefix_len = usize::from(take);
            prefix[prefix_len..prefix_len + xml_prefix_len]
                .copy_from_slice(&chunk[..xml_prefix_len]);
            if usize::from(*len) < prefix.len() {
                self.streamed_write_state =
                    StreamedWriteState::Active(Box::new(StreamedWriteContext {
                        message,
                        pending,
                        db_collation,
                        value_binding,
                        value_opened,
                        xml_bom_state,
                        null_signaled,
                        timeout_sec,
                        prepared,
                        table,
                        awaiting_deferred,
                    }));
                return Ok(());
            }
            xml_had_bom = *prefix == [0xFF, 0xFE];
        }

        let mut packet_writer = PacketWriter::resume(message, self.transport.as_writer());
        let result = async {
            // Lazily write the unknown-length opener on the first chunk. Deferring
            // it (rather than emitting it at header time) is what lets a streamed
            // parameter still resolve to NULL before any data is sent.
            if !value_opened {
                packet_writer.write_u64_async(PLP_UNKNOWN_LEN).await?;
            }
            if let StreamedXmlBomState::Pending { prefix, len } = &xml_bom_state {
                packet_writer.write_u32_async(2).await?;
                packet_writer.write_async(&[0xFF, 0xFE]).await?;
                if !xml_had_bom {
                    packet_writer.write_u32_async(u32::from(*len)).await?;
                    packet_writer
                        .write_async(&prefix[..usize::from(*len)])
                        .await?;
                }
                let remainder = &chunk[xml_prefix_len..];
                if !remainder.is_empty() {
                    packet_writer
                        .write_u32_async(remainder.len() as u32)
                        .await?;
                    packet_writer.write_async(remainder).await?;
                }
            } else {
                packet_writer.write_u32_async(chunk.len() as u32).await?;
                packet_writer.write_async(chunk).await?;
            }
            Ok(())
        }
        .await;
        let message = packet_writer.suspend();

        let result = result.and_then(|()| message.check_cancellation());
        match result {
            Ok(()) => {
                // Chunk framed cleanly: re-park the message so the next chunk or
                // the terminator continues exactly where this one left off. The
                // opener is now on the wire, so the value is committed as present.
                self.streamed_write_state =
                    StreamedWriteState::Active(Box::new(StreamedWriteContext {
                        message,
                        pending,
                        db_collation,
                        value_binding,
                        value_opened: true,
                        xml_bom_state: match xml_bom_state {
                            StreamedXmlBomState::Pending { .. } => StreamedXmlBomState::Written,
                            other => other,
                        },
                        null_signaled: false,
                        timeout_sec,
                        prepared,
                        table,
                        awaiting_deferred,
                    }));
                Ok(())
            }
            Err(e) => {
                self.retract_partial_request(message).await;
                Err(e)
            }
        }
    }

    /// Aborts an in-progress streamed PLP write after a mid-stream failure.
    ///
    /// The half-written RPC message is dropped rather than re-parked, so a
    /// subsequent [`write_streamed_chunk`](Self::write_streamed_chunk) or
    /// [`end_streamed_param`](Self::end_streamed_param) fails cleanly (no active
    /// stream) instead of appending to a corrupt message. The transport is closed
    /// because RESETCONNECTION applies only to a subsequent request and cannot
    /// terminate this incomplete RPC.
    ///
    /// The request is lost, but the session need not be: the open-batch flag is
    /// cleared here, so a caller that keeps the client alive will pass
    /// `is_recovery_possible` and reconnect on its next
    /// [`check_and_reconnect`](Self::check_and_reconnect).
    pub(super) async fn abort_streamed_write(&mut self) {
        self.streamed_write_state = StreamedWriteState::Idle;
        self.execution_context.set_has_open_batch(false);
        // A streamed `sp_prepexec` armed a capture for the `@handle` RETURNVALUE
        // that will now never arrive; leaving it armed would divert an unrelated
        // RPC's first return value into the handle map.
        self.abort_pending_prepare_capture();
        self.transport.mark_known_dead();
        if let Err(error) = self.transport.close_transport().await {
            warn!(%error, "Failed to close transport after streamed write abort");
        }
    }

    /// Cancels an in-progress streamed PLP write while the client is parked in
    /// [`StreamedParamStatus::NeedData`](StreamedParamStatus::NeedData),
    /// discarding the half-written RPC.
    ///
    /// This is the supported way for a caller to bail out of a streamed
    /// parameter sequence once [`begin_sp_executesql`](Self::begin_sp_executesql)
    /// has parked a message (for example, to service `SQLCancel` while an ODBC
    /// driver is between `SQLPutData` calls, or to unwind after the driver
    /// rejects a chunk). After this returns, no streamed write is active, so a
    /// subsequent [`write_streamed_chunk`](Self::write_streamed_chunk),
    /// [`write_streamed_null`](Self::write_streamed_null), or
    /// [`end_streamed_param`](Self::end_streamed_param) fails with a usage
    /// error. Calling this with no streamed write active is a no-op.
    ///
    /// The connection normally survives, which is what lets an application keep
    /// using a statement after a cancelled or rejected data-at-execution
    /// sequence. How that is achieved depends on how much of the request has
    /// escaped, mirroring msodbcsql's state-aware cancel:
    ///
    /// - nothing sent yet: the parked message is dropped locally and no bytes
    ///   go to the server at all;
    /// - partially sent: the message is closed with an EOM | IGNORE packet so
    ///   the server discards it, and the DONE it answers with is consumed.
    ///
    /// Only if that handshake fails does the transport close, since the request
    /// is then neither complete nor retractable.
    pub async fn cancel_streamed_write(&mut self) {
        let StreamedWriteState::Active(context) =
            std::mem::replace(&mut self.streamed_write_state, StreamedWriteState::Idle)
        else {
            return;
        };
        // Same reasoning as `abort_streamed_write`: a cancelled `sp_prepexec`
        // never yields its `@handle`, so the capture must not stay armed.
        self.abort_pending_prepare_capture();

        if context.message.nothing_sent() {
            // Not a plain drop: the message consumed the connection's pending
            // RESETCONNECTION bit when it was opened, and it never reached the
            // network to carry it. `abandon` puts it back so the next request
            // does, keeping the pool's one-shot reset honest.
            context.message.abandon(self.transport.as_writer());
            self.execution_context.set_has_open_batch(false);
            return;
        }

        match self.withdraw_sent_message(context.message).await {
            Withdrawal::Done | Withdrawal::ConnectionAlreadyDead => {
                self.execution_context.set_has_open_batch(false);
            }
            Withdrawal::Failed(error) => {
                warn!(%error, "Failed to withdraw a cancelled streamed write");
                self.abort_streamed_write().await;
            }
            Withdrawal::WriteAbandoned(error) => {
                warn!(%error, "Abandoned a cancelled streamed write mid-write");
                self.retire_without_writing();
            }
        }
    }

    /// Gives up a request whose serialization failed, so the failure costs the
    /// request rather than the connection.
    ///
    /// How depends on how much of the message reached the server: nothing is
    /// discarded locally, part is withdrawn with `EOM | IGNORE`, and all of it is
    /// cancelled with an attention. Without this the server holds a truncated
    /// message and answers 4002 on the *next* command.
    /// An interrupted packet write retires the transport without another write,
    /// even if earlier packets completed: neither IGNORE nor TLS shutdown is safe.
    pub(super) async fn retract_partial_request(&mut self, message: SuspendedMessage) {
        // Before anything that drains: a RETURNVALUE read with the capture still
        // armed would record a handle for a request that never ran.
        // `cancel_streamed_write` disarms up front for the same reason.
        self.abort_pending_prepare_capture();

        if message.send_incomplete() {
            self.retire_without_writing();
            return;
        }

        if message.nothing_sent() {
            // Not a plain drop: re-arm the RESETCONNECTION bit this message took.
            message.abandon(self.transport.as_writer());
            self.execution_context.set_has_open_batch(false);
            return;
        }

        if message.message_complete() {
            // The server has the whole request and will answer it, so there is
            // nothing to withdraw - an `EOM | IGNORE` would open a second message
            // and leave its DONE for the next command. Cancel with an attention
            // instead, which is msodbcsql's `STATE_BATCH_CMDSENT` arm. The
            // transport marks itself dead if the attention goes unacknowledged.
            //
            // Dropped rather than abandoned: this message carried its reset bit
            // all the way out and `note_reset_dispatched` recorded it, so the
            // acknowledgement is already being tracked. Re-arming would send it
            // twice.
            let timeout = message
                .cancellation_deadline()
                .map_or(Duration::from_secs(ATTENTION_TIMEOUT_SECONDS), |deadline| {
                    deadline.saturating_duration_since(tokio::time::Instant::now())
                });
            drop(message);
            // `send_attention_and_wait` logs its own timeouts, but the write
            // failure path returns without logging - and that is the one that
            // costs a connection.
            if let Err(error) = self.send_attention_with_timeout(timeout).await {
                warn!(%error, "Failed to cancel a fully sent request");
            }
            return;
        }

        match self.withdraw_sent_message(message).await {
            Withdrawal::Done | Withdrawal::ConnectionAlreadyDead => {
                self.execution_context.set_has_open_batch(false);
            }
            Withdrawal::Failed(error) => {
                warn!(%error, "Failed to withdraw a partially sent request");
                self.abort_partial_request().await;
            }
            Withdrawal::WriteAbandoned(error) => {
                warn!(%error, "Abandoned a partially sent request mid-write");
                self.retire_without_writing();
            }
        }
    }

    /// Withdraws with `EOM | IGNORE`. A configured cancellation budget covers
    /// the write and drain together; otherwise the historical TDS limits apply.
    pub(super) async fn withdraw_sent_message(&mut self, message: SuspendedMessage) -> Withdrawal {
        let deadline = message.cancellation_deadline();
        self.withdraw_sent_message_with_deadline(message, deadline)
            .await
    }

    pub(super) async fn withdraw_sent_message_with_deadline(
        &mut self,
        message: SuspendedMessage,
        deadline: Option<tokio::time::Instant>,
    ) -> Withdrawal {
        // Cached read, not a live socket probe, which would see the server's
        // answer to the half-written request as pending data and report alive.
        // msodbcsql's `FIsConnectionDead` is likewise a cached flag.
        if self.transport.connection_known_dead() {
            // Dead or not, opening this message took the connection's one-shot
            // reset arm; hand it back rather than swallowing it in a plain drop.
            message.abandon(self.transport.as_writer());
            return Withdrawal::ConnectionAlreadyDead;
        }

        // Read before `resume` takes it: the server discards an ignored message
        // whole, so a reset bit already on the wire has to ride a later request.
        let carried_reset = message.reset_mode();

        if let Some(mars) = self.mars.clone() {
            let effective_deadline =
                deadline.unwrap_or_else(|| tokio::time::Instant::now() + CANCEL_TIMEOUT);
            return self
                .withdraw_mars_sent_message(
                    &mars,
                    message,
                    carried_reset,
                    deadline,
                    effective_deadline,
                )
                .await;
        }

        let mut packet_writer = PacketWriter::resume(
            message
                .with_write_timeout(if deadline.is_some() {
                    None
                } else {
                    Some(CANCEL_WRITE_TIMEOUT_SECS)
                })
                .without_cancellation(),
            self.transport.as_writer(),
        );
        // A configured cancellation deadline replaces the writer's request
        // budget. Either deadline must retire a write abandoned mid-record.
        let ignored = tokio::time::timeout_at(
            deadline.unwrap_or_else(|| tokio::time::Instant::now() + CANCEL_TIMEOUT),
            packet_writer.cancel_current_message(),
        )
        .await;
        let message = packet_writer.suspend();
        let send_incomplete = message.send_incomplete();
        drop(message);
        match ignored {
            Ok(Ok(())) => {}
            Ok(Err(error)) if send_incomplete => return Withdrawal::WriteAbandoned(error),
            Ok(Err(error)) => return Withdrawal::Failed(error),
            Err(_) => {
                return Withdrawal::WriteAbandoned(crate::error::Error::TimeoutError(
                    crate::error::TimeoutErrorType::String(
                        "Timed out sending the ignore packet".to_string(),
                    ),
                ));
            }
        }

        let _ = self.rearm_withdrawn_reset(carried_reset);

        // The server acknowledges an ignored message with a DONE. Leaving it
        // unread would desynchronize the next command.
        let budget = deadline.map_or(CANCEL_TIMEOUT, |deadline| {
            deadline.saturating_duration_since(tokio::time::Instant::now())
        });
        let saved_timeout = self.remaining_request_timeout.replace(budget);
        let saved_cancel = self.cancel_handle.take();
        let drained = if let Some(deadline) = deadline {
            match tokio::time::timeout_at(deadline, self.drain_stream()).await {
                Ok(result) => result,
                Err(_) => {
                    self.mark_failed_request_dead();
                    Err(crate::error::Error::TimeoutError(
                        crate::error::TimeoutErrorType::String(
                            "Timed out draining an ignored request".to_string(),
                        ),
                    ))
                }
            }
        } else {
            self.drain_stream().await
        };
        self.cancel_handle = saved_cancel;
        self.remaining_request_timeout = saved_timeout;
        match drained {
            Ok(_) => Withdrawal::Done,
            Err(error) => Withdrawal::Failed(error),
        }
    }

    /// Withdraws a partially-sent MARS message with `EOM | IGNORE` and validates
    /// strictly one single-message reply (`[INFO*] DONE(DONE_ERROR, !MORE,
    /// !ATTN, !RPC_IN_BATCH, !SRVERROR)`, `docs/protocols/spec-ambiguities.md`,
    /// `MS-TDS 2.2.1.7`) with per-poll exact deadline gating and post-EOM
    /// catch-up across all buffer tiers.
    ///
    /// Arms `MarsWithdrawalGuard` *before* sending `IGNORE`, so dropping the
    /// future during `IGNORE` flush/credit wait, during reply drain, or during
    /// `Busy` catch-up — as well as any expiry, disqualifying prefix token,
    /// premature EOM, or trailing payload — retires `mars` immediately without
    /// handing back any carried reset.
    async fn withdraw_mars_sent_message(
        &mut self,
        mars: &Arc<crate::connection::mars::MarsConnection>,
        message: SuspendedMessage,
        carried_reset: ResetConnectionMode,
        explicit_deadline: Option<tokio::time::Instant>,
        effective_deadline: tokio::time::Instant,
    ) -> Withdrawal {
        use crate::connection::mars::bounded_wait;
        use crate::connection::transport::network_transport::SmpSettlement;
        use crate::connection::transport::smp::ReuseProbe;

        struct MarsWithdrawalGuard<'a> {
            client: &'a mut TdsClient,
            mars: &'a Arc<crate::connection::mars::MarsConnection>,
            completed: bool,
        }
        impl Drop for MarsWithdrawalGuard<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    self.client.transport.mark_known_dead();
                    self.mars.mark_unrecoverable();
                }
            }
        }

        let mut guard = MarsWithdrawalGuard {
            client: self,
            mars,
            completed: false,
        };

        let mut packet_writer = PacketWriter::resume(
            message
                .with_write_timeout(if explicit_deadline.is_some() {
                    None
                } else {
                    Some(CANCEL_WRITE_TIMEOUT_SECS)
                })
                .without_cancellation(),
            guard.client.transport.as_writer(),
        );
        // Propagate `effective_deadline` into `PacketWriter` -> `NetworkWriter::send_until`
        // -> `send_smp_until` so under-lock inline and queued SMP commit checks enforce
        // the exact deadline even if `entry.core` contention crosses expiry within a poll.
        packet_writer.set_tokio_operation_deadline(Some(effective_deadline));
        let ignored = bounded_wait(
            packet_writer.cancel_current_message(),
            Some(effective_deadline),
            None,
            "sending the ignore packet",
        )
        .await;
        let suspended = packet_writer.suspend();
        let send_incomplete = suspended.send_incomplete();
        drop(suspended);
        match ignored {
            Ok(Ok(())) => {}
            Ok(Err(error)) if send_incomplete => return Withdrawal::WriteAbandoned(error),
            Ok(Err(error)) => return Withdrawal::Failed(error),
            Err(timeout_err) => return Withdrawal::WriteAbandoned(timeout_err),
        }

        let hand_back_reset = guard.client.rearm_withdrawn_reset(carried_reset);
        guard.client.interrupted_read_settled = false;
        guard.client.abort_pending_prepare_capture();

        let Some(net) = guard.client.transport.as_network_mut() else {
            return Withdrawal::Failed(crate::error::Error::ProtocolError(
                "MARS withdrawal requires an SMP network transport".to_string(),
            ));
        };
        match bounded_wait(
            net.drain_withdrawal_answer(effective_deadline),
            Some(effective_deadline),
            None,
            "draining an ignored request",
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) | Err(err) => return Withdrawal::Failed(err),
        }

        match net.probe_smp_arrived() {
            ReuseProbe::Clean => {}
            ReuseProbe::Busy => {
                // `probe_smp_arrived` hit a partial frame in `io.rx`, exhausted
                // its inline frame budget, or saw `io` busy. Await a fresh
                // catch-up within `effective_deadline` so any undispatched
                // trailing frame for this SID is visible before judging
                // `smp_settlement()`, without blanket-rejecting busy siblings.
                match bounded_wait(
                    net.see_smp_arrived(),
                    Some(effective_deadline),
                    None,
                    "catching up after MARS withdrawal EOM",
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        return Withdrawal::Failed(crate::error::Error::ConnectionClosed(
                            "SMP transport closed during MARS withdrawal validation".to_string(),
                        ));
                    }
                    Err(err) => return Withdrawal::Failed(err),
                }
            }
            ReuseProbe::Stopped => {
                return Withdrawal::Failed(crate::error::Error::ConnectionClosed(
                    "SMP transport closed during MARS withdrawal validation".to_string(),
                ));
            }
        }

        // The withdrawal reply `[INFO*] DONE(DONE_ERROR)` has been validated
        // through EOM; clear inbound history recorded from reading that reply
        // and detach `carrier_disposition` (matching `on_reset_connection_ack`)
        // so neither trailing zero-length `DATA + FIN` nor a later clean
        // request followed by a clean peer-`FIN` start refusal on this checkout
        // is poisoned by obsolete carrier history. Any subsequent failure still
        // retires `mars` unconditionally via `MarsWithdrawalGuard::drop`.
        if let Some(disp) = guard.client.mars_disposition() {
            disp.clear_inbound_for_clean_withdrawal();
        }
        let Some(net) = guard.client.transport.as_network_mut() else {
            return Withdrawal::Failed(crate::error::Error::ProtocolError(
                "MARS withdrawal requires an SMP network transport".to_string(),
            ));
        };
        net.set_carrier_disposition(None);
        let settlement = net.smp_settlement();
        let clean_post_withdrawal =
            matches!(settlement, SmpSettlement::Clean | SmpSettlement::Ended)
                || (settlement == SmpSettlement::Close && net.is_clean_peer_fin_without_payload());
        if !clean_post_withdrawal || guard.client.transport.connection_known_dead() {
            return Withdrawal::Failed(crate::error::Error::ProtocolError(
                "MARS withdrawal answer left trailing or unsettled session state; retiring shared connection"
                    .to_string(),
            ));
        }
        // Check exact deadline *after* `net.smp_settlement()` (which acquires
        // `entry.core`) immediately before disarming `MarsWithdrawalGuard`.
        if tokio::time::Instant::now() >= effective_deadline {
            return Withdrawal::Failed(crate::error::Error::TimeoutError(
                crate::error::TimeoutErrorType::String(
                    "Timed out draining an ignored request".to_string(),
                ),
            ));
        }

        guard.completed = true;
        drop(guard);
        if hand_back_reset {
            self.hand_back_withdrawn_mars_reset();
        }
        Withdrawal::Done
    }

    /// Hands back the RESETCONNECTION bit a withdrawn message carried away.
    ///
    /// Packet #1 recorded the dispatch, but the server discards the whole
    /// ignored message, reset included. Leaving that record set would make the
    /// withdrawal's own DONE look like a request that ran without resetting, and
    /// `observe_response_token` would condemn a connection that is still fine.
    ///
    /// Deliberately diverges from msodbcsql, which clears `m_fResetConnection`
    /// as the bit goes out (`SendPacket`, `tds/TdsSend.cpp`) and re-arms only on
    /// pooled reuse (`odbc/sqlcmisc.cpp`). It has the same hole and never
    /// notices, having no reset-acknowledgement check to break.
    ///
    /// A MARS reset is re-armed on the connection, where any session's next
    /// request can take it, so only once the server has answered the withdrawal:
    /// returns `true` when [`Self::hand_back_withdrawn_mars_reset`] must follow
    /// that answer.
    pub(super) fn rearm_withdrawn_reset(&mut self, carried_reset: ResetConnectionMode) -> bool {
        if carried_reset == ResetConnectionMode::None {
            return false;
        }
        if self.mars_state.is_some() {
            self.transport.as_writer().take_reset_dispatched();
            self.reset_state = ResetAckState::Idle;
            return true;
        }
        // Also clears the dispatch record packet 1 left behind.
        self.transport.as_writer().set_reset_mode(carried_reset);
        false
    }

    /// Records that a MARS reset's carrying message was answered as withdrawn so
    /// its carrier guard re-arms the reset on the connection.
    fn hand_back_withdrawn_mars_reset(&mut self) {
        if let Some(state) = self.mars_state.as_mut() {
            state.reset_withdrawn = true;
        }
    }

    /// Completes a send, retracting the half-sent message when serialization
    /// failed so the failure costs the request rather than the connection.
    ///
    /// SQL batch and RPC sends that can fail after bytes reach an otherwise
    /// usable transport must pass their result and suspended message here.
    /// TODO(AB#47772): move these sends behind one API.
    ///
    /// The `drop(rpc)` stays at each call site: `SqlRpc` borrows
    /// `&self.execution_context`, so that borrow has to end before `&mut self`.
    pub(in crate::connection) async fn finish_send(
        &mut self,
        serialize_result: TdsResult<()>,
        message: SuspendedMessage,
    ) -> TdsResult<()> {
        if let Err(e) = serialize_result {
            self.retract_partial_request(message).await;
            return Err(e);
        }
        // Below the error return so a retracted request cannot leave the flag
        // set. Harmless either way today -- `finish_execute` is the only drain
        // point and is unreachable once a send site has failed, so a stale
        // `true` is always overwritten by the next send's assignment before
        // anything reads it -- but the contract the accessor documents is "the
        // most recently *sent* message", and only this order matches it.
        self.code_page_conversion_loss = message.code_page_conversion_loss();
        // A dropped `abandon_query` must not hide this response's outputs.
        self.discarding_response = false;
        Ok(())
    }

    /// Closes the transport after a request could not be retracted.
    /// RESETCONNECTION applies to a later request and cannot terminate an
    /// incomplete one, so the socket is all that is left to discard. Clearing
    /// the open-batch flag lets the next `check_and_reconnect` recover.
    pub(super) async fn abort_partial_request(&mut self) {
        self.mark_failed_request_dead();
        if let Err(error) = self.transport.close_transport().await {
            warn!(%error, "Failed to close transport after a partial request abort");
        }
    }

    /// Discards an incomplete write without TLS shutdown, including on later close.
    /// A completed send failure has already marked the transport dead and retains
    /// its recovery policy; interrupting a still-live send disables recovery.
    pub(in crate::connection) fn retire_without_writing(&mut self) {
        if !self.transport.connection_known_dead() {
            self.recovery_context.session_recovery_negotiated = false;
        }
        self.mark_failed_request_dead();
        self.transport.abort_transport();
    }

    pub(super) fn mark_failed_request_dead(&mut self) {
        self.execution_context.set_has_open_batch(false);
        self.abort_pending_prepare_capture();
        self.transport.mark_known_dead();
    }

    /// Marks the streamed parameter currently open for data as SQL NULL.
    ///
    /// Call this instead of [`write_streamed_chunk`](Self::write_streamed_chunk)
    /// when a data-at-execution parameter resolves to NULL (the ODBC
    /// `SQLPutData(SQL_NULL_DATA)` case). No bytes are written now; when the
    /// parameter is closed with [`end_streamed_param`](Self::end_streamed_param)
    /// or [`end_execute_prepared_param`](Self::end_execute_prepared_param)
    /// the driver emits `PLP_NULL` instead of an unknown-length opener +
    /// terminator. Mirrors msodbcsql, which writes `VARMAX_LENGTH_NULL` with no
    /// chunks for a DAE parameter that resolves to NULL. Inside a streamed
    /// table it marks the open cell, written when
    /// [`end_streamed_tvp_cell`](Self::end_streamed_tvp_cell) closes it.
    ///
    /// # Errors
    /// Returns a usage error if no streamed parameter is currently open, if a
    /// streamed table has no cell open, or if
    /// value chunks have already been written for this parameter (a value that
    /// has begun streaming cannot become NULL).
    pub fn write_streamed_null(&mut self) -> TdsResult<()> {
        if self.streamed_table_without_open_cell() {
            return Err(UsageError(
                "write_streamed_null requires an open table-valued parameter cell; call \
                 begin_streamed_tvp_cell first."
                    .to_string(),
            ));
        }
        let ctx = match std::mem::replace(&mut self.streamed_write_state, StreamedWriteState::Idle)
        {
            StreamedWriteState::Active(ctx) => ctx,
            StreamedWriteState::Idle => {
                return Err(UsageError(
                    "write_streamed_null called with no active streamed parameter.".to_string(),
                ));
            }
        };
        let StreamedWriteContext {
            message,
            pending,
            db_collation,
            value_binding,
            value_opened,
            xml_bom_state,
            null_signaled: _,
            timeout_sec,
            prepared,
            table,
            awaiting_deferred,
        } = *ctx;

        if awaiting_deferred {
            self.streamed_write_state =
                StreamedWriteState::Active(Box::new(StreamedWriteContext {
                    message,
                    pending,
                    db_collation,
                    value_binding,
                    value_opened,
                    xml_bom_state,
                    null_signaled: false,
                    timeout_sec,
                    prepared,
                    table,
                    awaiting_deferred,
                }));
            return Err(UsageError(
                "write_streamed_null cannot replace a deferred streamed parameter.".to_string(),
            ));
        }

        if value_opened || xml_bom_state.has_pending_bytes() {
            // Data was already supplied, so the value cannot become NULL. Re-park
            // the message — this is a caller sequencing error.
            self.streamed_write_state =
                StreamedWriteState::Active(Box::new(StreamedWriteContext {
                    message,
                    pending,
                    db_collation,
                    value_binding,
                    value_opened,
                    xml_bom_state,
                    null_signaled: false,
                    timeout_sec,
                    prepared,
                    table,
                    awaiting_deferred,
                }));
            return Err(UsageError(
                "write_streamed_null called after value chunks were already written.".to_string(),
            ));
        }

        self.streamed_write_state = StreamedWriteState::Active(Box::new(StreamedWriteContext {
            message,
            pending,
            db_collation,
            value_binding,
            value_opened: false,
            xml_bom_state,
            null_signaled: true,
            timeout_sec,
            prepared,
            table,
            awaiting_deferred,
        }));
        Ok(())
    }

    /// Closes the streamed parameter currently open for data.
    ///
    /// The current parameter's value is closed on the wire:
    /// - if it was marked NULL via [`write_streamed_null`](Self::write_streamed_null),
    ///   `PLP_NULL` is written (no opener, no terminator);
    /// - if one or more chunks were written, the `PLP_TERMINATOR` is written; and
    /// - if neither (an untouched parameter), the unknown-length opener +
    ///   terminator are written, encoding a present, zero-length value.
    ///
    /// A streamed table closes with its end-of-rows token instead; it can only
    /// close between rows, with no cell open, and closing it before any row
    /// sends an empty table.
    ///
    /// If more streamed parameters remain, the next one's header is written and
    /// [`StreamedParamStatus::NeedData`] is returned (stream its chunks next).
    /// When the last streamed parameter closes, the RPC message is finalized and
    /// sent, then the real server result is returned in
    /// [`StreamedParamStatus::Complete`].
    /// For a prepared stream, use
    /// [`end_execute_prepared_param`](Self::end_execute_prepared_param) instead.
    ///
    /// # Errors
    /// Returns a usage error if no streamed parameter is currently open or a
    /// streamed table is mid-row, or an I/O error if sending fails.
    pub async fn end_streamed_param(&mut self) -> TdsResult<StreamedParamStatus> {
        self.end_streamed_param_inner(None, None).await
    }

    /// Supplies a collected value at a deferred point in an open streamed RPC.
    ///
    /// The deferred parameter's declaration was written before streaming began;
    /// the supplied value must match its name and output direction.
    pub async fn end_streamed_param_with_deferred_value(
        &mut self,
        value: RpcParameter,
    ) -> TdsResult<StreamedParamStatus> {
        self.end_streamed_param_inner(None, Some(value)).await
    }

    /// Closes a parameter opened by [`begin_execute_prepared`](Self::begin_execute_prepared).
    ///
    /// Pass the same statement and orphan slot supplied at begin. Once the
    /// complete request is sent, the statement receives its new identity and
    /// the piggybacked orphan is consumed, even if reading the response fails.
    /// Cancellation or failure before that boundary leaves both unchanged.
    pub async fn end_execute_prepared_param(
        &mut self,
        statement: &mut PreparedStatement,
        orphaned: &mut Option<StatementId>,
    ) -> TdsResult<StreamedParamStatus> {
        self.end_streamed_param_inner(Some((statement, orphaned)), None)
            .await
    }

    /// Closes a deferred value in a prepared streamed RPC and resumes the send.
    /// The value must match the deferred parameter's name and output direction.
    pub async fn end_execute_prepared_param_with_deferred_value(
        &mut self,
        statement: &mut PreparedStatement,
        orphaned: &mut Option<StatementId>,
        value: RpcParameter,
    ) -> TdsResult<StreamedParamStatus> {
        self.end_streamed_param_inner(Some((statement, orphaned)), Some(value))
            .await
    }

    pub(super) async fn end_streamed_param_inner(
        &mut self,
        prepared_target: Option<(&mut PreparedStatement, &mut Option<StatementId>)>,
        deferred_value: Option<RpcParameter>,
    ) -> TdsResult<StreamedParamStatus> {
        if let StreamedWriteState::Active(ctx) = &self.streamed_write_state
            && ctx.awaiting_deferred != deferred_value.is_some()
        {
            return Err(UsageError(
                "A deferred streamed parameter must be closed with its converted value."
                    .to_string(),
            ));
        }
        if let StreamedWriteState::Active(ctx) = &self.streamed_write_state
            && ctx.prepared.is_some() != prepared_target.is_some()
        {
            return Err(UsageError(
                "Prepared streams must be closed with end_execute_prepared_param; other streams with end_streamed_param."
                    .to_string(),
            ));
        }
        if let StreamedWriteState::Active(ctx) = &self.streamed_write_state
            && ctx
                .table
                .as_deref()
                .is_some_and(|table| !table.at_row_boundary())
        {
            return Err(UsageError(
                "A table-valued parameter can only be closed between rows, with no cell open."
                    .to_string(),
            ));
        }
        let ctx = match std::mem::replace(&mut self.streamed_write_state, StreamedWriteState::Idle)
        {
            StreamedWriteState::Active(ctx) => ctx,
            StreamedWriteState::Idle => {
                return Err(UsageError(
                    "end_streamed_param called with no active streamed parameter.".to_string(),
                ));
            }
        };
        let StreamedWriteContext {
            message,
            mut pending,
            db_collation,
            value_binding,
            value_opened,
            xml_bom_state,
            null_signaled,
            timeout_sec,
            prepared,
            table,
            awaiting_deferred,
        } = *ctx;
        self.remaining_request_timeout = timeout_sec.map(|s| Duration::from_secs(u64::from(s)));

        // Check the supplied value before the writer borrows the transport, but
        // handle a rejection like a write failure so the partial RPC is retracted.
        let deferred_features = self.ensure_parameter_features_supported(deferred_value.iter());
        let mut packet_writer = PacketWriter::resume(message, self.transport.as_writer());

        // Close the current value, write the materialized values up to the next
        // streamed one, then either open that one's header or finalize the
        // send. Anything that fails mid-message aborts the whole streamed write.
        let write_outcome = async {
            if awaiting_deferred {
                let marker = pending.pop_front().ok_or_else(|| {
                    UsageError("Deferred streamed parameter is missing from the RPC.".to_string())
                })?;
                let value = deferred_value.as_ref().ok_or_else(|| {
                    UsageError("Deferred streamed parameter value is missing.".to_string())
                })?;
                if !marker.is_deferred_data_at_exec()
                    || value.is_data_at_exec()
                    || marker.name != value.name
                    || marker.is_output() != value.is_output()
                {
                    return Err(UsageError(
                        "Converted value does not match the deferred streamed parameter."
                            .to_string(),
                    ));
                }
                deferred_features?;
                value
                    .serialize(
                        &mut packet_writer,
                        &db_collation,
                        value_binding == ValueBinding::ByOrdinal,
                        &GenericEncoder::new(),
                    )
                    .await?;
            } else if table.is_some() {
                // The rows are complete (checked above); end the row set.
                packet_writer.write_byte_async(TVP_END_TOKEN).await?;
            } else if null_signaled {
                // NULL: the length field is PLP_NULL and no chunks/terminator
                // follow.
                packet_writer.write_u64_async(PLP_NULL).await?;
            } else {
                // An untouched parameter never wrote its opener; write it now so
                // the value is a present, zero-length value rather than absent.
                if !value_opened {
                    packet_writer.write_u64_async(PLP_UNKNOWN_LEN).await?;
                }
                if let StreamedXmlBomState::Pending { prefix, len } = &xml_bom_state {
                    packet_writer.write_u32_async(2).await?;
                    packet_writer.write_async(&[0xFF, 0xFE]).await?;
                    if *len != 0 {
                        packet_writer.write_u32_async(u32::from(*len)).await?;
                        packet_writer
                            .write_async(&prefix[..usize::from(*len)])
                            .await?;
                    }
                }
                packet_writer.write_u32_async(PLP_TERMINATOR).await?;
            }
            let encoder = GenericEncoder::new();
            while let Some(next) = pending.pop_front() {
                if next.is_deferred_data_at_exec() {
                    let next_name = next.name.clone().ok_or_else(|| {
                        UsageError("Deferred streamed parameter has no name.".to_string())
                    })?;
                    let next_xml_bom_state = StreamedXmlBomState::for_param(&next);
                    pending.push_front(next);
                    return Ok(Some((next_name, next_xml_bom_state, None, true)));
                }
                if !next.is_data_at_exec() {
                    write_rpc_value(
                        &next,
                        &mut packet_writer,
                        &db_collation,
                        value_binding,
                        &encoder,
                    )
                    .await?;
                    continue;
                }
                let next_name = next
                    .name
                    .clone()
                    .expect("streamed parameter names validated at begin");
                let next_xml_bom_state = StreamedXmlBomState::for_param(&next);
                next.serialize(
                    &mut packet_writer,
                    &db_collation,
                    value_binding == ValueBinding::ByOrdinal,
                    &encoder,
                )
                .await?;
                let next_table = streamed_tvp::StreamedTableCursor::open(next);
                return Ok(Some((next_name, next_xml_bom_state, next_table, false)));
            }
            packet_writer.finalize().await?;
            Ok(None)
        }
        .await;

        let message = packet_writer.suspend();
        // A completed final packet can still return a timeout or callback
        // error. Settle ownership from the wire state, not the Result.
        if message.message_complete()
            && let (Some(prepared), Some((statement, orphaned))) =
                (prepared.as_ref(), prepared_target)
        {
            if let Some(id) = prepared.orphaned {
                self.prepared_handles.remove(&id);
                self.prepared_param_encryption.remove(&id);
                *orphaned = None;
            }
            if let Some(id) = prepared.issued_id {
                statement.materialize(id, prepared.declaration.clone());
            }
        }

        let write_outcome =
            write_outcome.and_then(|next| message.check_cancellation().map(|()| next));
        match write_outcome {
            // Another streamed parameter is now open for data.
            Ok(Some((next_name, xml_bom_state, table, awaiting_deferred))) => {
                self.streamed_write_state =
                    StreamedWriteState::Active(Box::new(StreamedWriteContext {
                        message,
                        pending,
                        db_collation,
                        value_binding,
                        // Fresh parameter: its opener has not been written and it
                        // has not been marked NULL.
                        value_opened: false,
                        xml_bom_state,
                        null_signaled: false,
                        timeout_sec,
                        prepared,
                        table,
                        awaiting_deferred,
                    }));
                Ok(StreamedParamStatus::NeedData {
                    param_name: next_name,
                })
            }
            // Last streamed parameter closed and the message was sent: consume
            // the response exactly like execute_sp_executesql does. An
            // acknowledged ATTENTION costs only this request, not the session.
            Ok(None) => {
                // Values written in the prefix and after earlier resumes
                // flagged the suspended message; this is the first point the
                // whole message is complete. OR rather than assign: streamed
                // chunks report through `note_code_page_conversion_loss`.
                self.code_page_conversion_loss |= message.code_page_conversion_loss();
                drop(message);
                match self.position_on_first_result().await {
                    Ok(result) => Ok(StreamedParamStatus::Complete(result)),
                    // The server's error tokens were read like any response,
                    // so the stream is in sync and the session survives, as
                    // it does for a materialized execute.
                    Err(e @ crate::error::Error::SqlServerError { .. }) => {
                        self.abort_pending_prepare_capture();
                        Err(e)
                    }
                    Err(e) => {
                        if !self.take_settled_drain_interruption(&e) {
                            self.abort_streamed_write().await;
                        }
                        Err(e)
                    }
                }
            }
            // Terminator or next-parameter header write failed mid-message:
            // withdraw it rather than leaving it resumable or discarding the
            // connection for a failure that cost only the request.
            Err(e) => {
                self.retract_partial_request(message).await;
                Err(e)
            }
        }
    }
}
