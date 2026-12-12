// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

impl TdsClient {
    /// Executes a bulk load operation using zero-copy streaming.
    ///
    /// This method provides superior performance by eliminating per-row Vec allocations.
    /// Rows are serialized directly to the packet writer via the `BulkLoadRow` trait.
    ///
    /// # Performance Benefits
    ///
    /// - **Zero allocations per row**: No `dest_buffer.clone()` needed
    /// - **Direct serialization**: Columns written directly to TDS packet
    /// - **Column context reuse**: Created once, reused for all rows
    ///
    /// # Type Parameters
    ///
    /// * `R` - Row type implementing `BulkLoadRow` trait
    ///
    /// # Arguments
    ///
    /// * `table_name` - Target table name
    /// * `column_metadata` - Column metadata for destination columns
    /// * `options` - Bulk copy options
    /// * `timeout_sec` - Optional timeout in seconds
    /// * `cancel_handle` - Optional cancellation handle
    /// * `rows` - Vector of rows to insert
    /// * `resolved_mappings` - Column mapping information
    ///
    /// # Returns
    ///
    /// Returns the number of rows this client serialized to the wire, matching
    /// `Microsoft.Data.SqlClient`'s `SqlBulkCopy.RowsCopied` semantics. This is
    /// a client-side count, not the server's DONE token row count, so it is not
    /// affected by distributed engines that acknowledge one load with multiple
    /// DONE_COUNT tokens (issue #209). It also does not reflect server-side row
    /// count changes from triggers on the destination table.
    #[instrument(skip(self, rows), level = "info")]
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(crate) async fn execute_bulk_load_streaming_zerocopy<R>(
        &mut self,
        table_name: String,
        column_metadata: Vec<BulkCopyColumnMetadata>,
        options: BulkCopyOptions,
        timeout_sec: Option<u32>,
        operation_deadline: Option<Instant>,
        cancel_handle: Option<&CancelHandle>,
        rows: impl Iterator<Item = R>,
        resolved_mappings: &[ResolvedColumnMapping],
    ) -> TdsResult<u64>
    where
        R: BulkLoadRow,
    {
        self.try_execute_bulk_load_streaming_zerocopy(
            table_name,
            column_metadata,
            options,
            timeout_sec,
            operation_deadline,
            cancel_handle,
            rows.map(Ok),
            resolved_mappings,
        )
        .await
    }

    #[instrument(skip(self, rows), level = "info")]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn try_execute_bulk_load_streaming_zerocopy<R>(
        &mut self,
        table_name: String,
        column_metadata: Vec<BulkCopyColumnMetadata>,
        options: BulkCopyOptions,
        timeout_sec: Option<u32>,
        operation_deadline: Option<Instant>,
        cancel_handle: Option<&CancelHandle>,
        rows: impl Iterator<Item = TdsResult<R>>,
        resolved_mappings: &[ResolvedColumnMapping],
    ) -> TdsResult<u64>
    where
        R: BulkLoadRow,
    {
        let mut call = self.primary_call()?;
        let result = call
            .try_execute_bulk_load_streaming_zerocopy_impl(
                table_name,
                column_metadata,
                options,
                timeout_sec,
                operation_deadline,
                cancel_handle,
                rows,
                resolved_mappings,
            )
            .await;
        call.complete(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn try_execute_bulk_load_streaming_zerocopy_impl<R>(
        &mut self,
        table_name: String,
        column_metadata: Vec<BulkCopyColumnMetadata>,
        options: BulkCopyOptions,
        timeout_sec: Option<u32>,
        operation_deadline: Option<Instant>,
        cancel_handle: Option<&CancelHandle>,
        rows: impl Iterator<Item = TdsResult<R>>,
        resolved_mappings: &[ResolvedColumnMapping],
    ) -> TdsResult<u64>
    where
        R: BulkLoadRow,
    {
        if self.command_is_busy() {
            return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
        }

        self.begin_command();
        let reconnect_elapsed = self
            .check_connection(timeout_sec, cancel_handle, true, operation_deadline)
            .await?;
        let budget = Self::deduct_timeout(timeout_sec, reconnect_elapsed);
        let resolved = budget.into_timeout()?;
        let mut timeout_sec = resolved.seconds();
        let request_timeout = resolved.duration();

        // Keep the shorter recovery-adjusted budget, if any.
        let now = tokio::time::Instant::now().into_std();
        let operation_deadline = operation_deadline.map(|deadline| {
            request_timeout
                .and_then(|timeout| now.checked_add(timeout))
                .map_or(deadline, |request_deadline| deadline.min(request_deadline))
        });
        Self::bulk_copy_time_remaining(operation_deadline)?;

        self.remaining_request_timeout = request_timeout;
        self.cancel_handle = cancel_handle.map(|handle| handle.child_handle());

        self.transport.reset_reader();

        // This message's substitution accounting starts clean. Every exit below
        // publishes a verdict for *this* batch, so a failure before any row is
        // written must report no substitution rather than leave the previous
        // message's verdict standing (AB#47598).
        self.code_page_conversion_loss = false;

        // STEP 1: Filter column metadata to only include mapped columns
        // If we have column mappings, only include the destination columns that are mapped.
        // This allows SQL Server to handle NULL/defaults for unmapped columns.
        let mapped_column_metadata = if resolved_mappings.is_empty() {
            // No mappings specified - use all columns (ordinal mapping)
            column_metadata.clone()
        } else {
            // Filter to only mapped destination columns, preserving their order
            resolved_mappings
                .iter()
                .map(|mapping| column_metadata[mapping.destination_index].clone())
                .collect()
        };

        if self.negotiated_settings.vector_version() < 2
            && mapped_column_metadata.iter().any(|column| {
                column.sql_type == crate::datatypes::bulk_copy_metadata::SqlDbType::Vector
                    && column.scale == crate::datatypes::sqldatatypes::VectorBaseType::Float16 as u8
            })
        {
            return Err(UsageError(format!(
                "Vector float16 bulk copy requires negotiated vector version 2; current version is {}.",
                self.negotiated_settings.vector_version()
            )));
        }

        // Always Encrypted: when column encryption is negotiated and enabled,
        // resolve the plaintext CEK for each encrypted destination column so the
        // writer can encrypt row values and emit the encrypted COLMETADATA.
        //
        // With `allow_encrypted_value_modifications`, the caller supplies
        // ciphertext directly, so we skip CEK resolution entirely and let the
        // writer pass those values through verbatim.
        //
        // Resolved before the INSERT BULK preamble: once it is answered the server
        // waits for bulk data, which a key store failure would never send.
        let has_encrypted_columns = mapped_column_metadata.iter().any(|c| c.is_encrypted);
        let encrypt_bulk_copy = self.should_encrypt_bulk_copy() && has_encrypted_columns;
        let passthrough_ciphertext =
            encrypt_bulk_copy && options.allow_encrypted_value_modifications;

        let plaintext_ceks: Vec<Option<std::sync::Arc<zeroize::Zeroizing<Vec<u8>>>>> =
            if encrypt_bulk_copy && !passthrough_ciphertext {
                use crate::security::keystore::decrypt_cek;

                let (providers, cek_cache, trusted_key_paths) = {
                    let client_context = self.login_context().ok_or_else(|| {
                        crate::error::Error::ColumnEncryptionError(
                            "Cannot encrypt bulk copy values without a client context".to_string(),
                        )
                    })?;
                    (
                        client_context.column_encryption_key_store_providers.clone(),
                        client_context.cek_cache.clone(),
                        client_context
                            .trusted_key_paths_for_current_server()
                            .to_vec(),
                    )
                };

                let mut ceks = Vec::with_capacity(mapped_column_metadata.len());
                for col in &mapped_column_metadata {
                    match &col.encryption {
                        Some(enc) => {
                            let cek = decrypt_cek(
                                &providers,
                                &cek_cache,
                                &enc.cek_entry,
                                &trusted_key_paths,
                            )
                            .await?;
                            ceks.push(Some(cek));
                        }
                        None => ceks.push(None),
                    }
                }
                ceks
            } else {
                Vec::new()
            };

        // STEP 2: Send INSERT BULK command and consume response
        // Use the filtered metadata so the command only references mapped columns
        let insert_bulk_command =
            build_insert_bulk_command(&table_name, &mapped_column_metadata, &options)?;
        // Held until the data message is sent: the rows load in the transaction
        // the preamble ran in.
        let mars_txn_guard = self
            .stamp_mars_transaction_within(&mut timeout_sec, operation_deadline, cancel_handle)
            .await?;
        self.send_batch_and_consume_response(
            insert_bulk_command,
            timeout_sec,
            operation_deadline,
            cancel_handle,
        )
        .await?;

        // STEP 3: Create streaming writer and begin
        let default_collation = self.get_collation();

        let mut packet_writer = PacketWriter::new(
            PacketType::BulkLoad,
            self.transport.as_writer(),
            timeout_sec,
            cancel_handle,
        );
        packet_writer.set_operation_deadline(operation_deadline);

        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet_writer,
            table_name,
            mapped_column_metadata,
            default_collation,
        );

        // Enable Always Encrypted serialization before writing metadata so the
        // COLMETADATA carries the CEK table and per-column crypto metadata. Under
        // ciphertext passthrough the metadata is still emitted, but values are
        // sent verbatim rather than encrypted, so no plaintext CEKs are attached.
        if passthrough_ciphertext {
            writer.set_column_encryption_enabled(true);
            writer.set_allow_encrypted_value_modifications(true);
        } else if !plaintext_ceks.is_empty() {
            writer.set_column_encryption_enabled(true);
            writer.set_plaintext_ceks(plaintext_ceks);
        }

        let write_result: TdsResult<()> = async {
            writer.begin().await?;
            for row in rows {
                let row = row?;
                writer.write_row_zerocopy(&row).await?;
            }
            Ok(())
        }
        .await;

        // Publish substitutions even on failure: earlier rows may already have
        // been applied. Finalization only writes DONE and cannot change the verdict.
        self.code_page_conversion_loss = writer.code_page_conversion_loss();

        let write_result = match write_result {
            Ok(()) => writer.finish().await,
            Err(error) => Err(error),
        };
        let message = writer.take_message();
        drop(writer);
        let rows_written = match write_result {
            Ok(rows_written) => rows_written,
            Err(original_error) => {
                if message.send_incomplete() {
                    // Neither ATTENTION nor TLS shutdown is safe after a
                    // partially written packet.
                    self.retire_without_writing();
                } else if message.send_attempted() && !message.message_complete() {
                    // MS-TDS 2.2.1.7: a request not completely sent is ended with
                    // EOM | IGNORE; ATTENTION may only follow a complete one.
                    self.retract_partial_request(message).await;
                } else {
                    drop(message);
                    let attention_timeout = Duration::from_secs(ATTENTION_TIMEOUT_SECONDS);
                    let _ = self
                        .send_attention_with_timeout_impl(attention_timeout)
                        .await;
                }
                return Err(original_error);
            }
        };
        drop(mars_txn_guard);

        // STEP 5: Drain the server response for error handling and INFO capture.
        if let Some(deadline) = operation_deadline {
            self.remaining_request_timeout =
                Some(deadline.saturating_duration_since(tokio::time::Instant::now().into_std()));
        }
        // Its returned count is informational only; callers receive the client-side
        // `rows_written` (see the `# Returns` doc and `consume_done_token`).
        if let Err(error) = self.consume_done_token().await {
            if !matches!(error, crate::error::Error::SqlServerError { .. }) {
                self.retire_after_failed_drain(&error);
            }
            return Err(error);
        }
        // MS-TDS 2.2.7.6: that DONE, without DONE_MORE, is the request's final one.
        self.release_mars_primary_session_if_clean();

        Ok(rows_written)
    }

    /// Consumes response tokens until a DONE token is received.
    ///
    /// Returns the last counted DONE row count. This value is currently
    /// informational: both call sites discard it, and the bulk-load path reports
    /// the client-side rows written instead (issue #209). It is retained for
    /// error/INFO draining and as defensive last-DONE_COUNT-wins hardening.
    ///
    /// This helper method implements the standard TDS response consumption pattern,
    /// handling INFO, ERROR, and DONE tokens appropriately.
    pub(super) async fn consume_done_token(&mut self) -> TdsResult<u64> {
        self.interrupted_read_settled = false;
        let parser_context = ParserContext::None(());
        let mut rows_affected = 0_u64;
        let mut collected_errors: Vec<SqlErrorInfo> = Vec::new();

        loop {
            let token = match self.next_response_token(&parser_context).await {
                Ok(token) => token,
                Err(error) => {
                    self.abort_mars_batch_env_if_dirty();
                    return Err(error);
                }
            };

            match token {
                Tokens::Done(done) | Tokens::DoneProc(done) | Tokens::DoneInProc(done) => {
                    info!("Done token: {:?}", done);

                    if done.has_error() && collected_errors.is_empty() {
                        self.abort_mars_batch_env_if_dirty();
                        return Err(crate::error::Error::ProtocolError(
                            "Server reported error in DONE token without preceding ERROR token"
                                .to_string(),
                        ));
                    }

                    // Distributed engines send multiple DONE_COUNT tokens each
                    // carrying the full count; summing them double-counts (#209).
                    // Last counted DONE wins.
                    if done.has_count() {
                        rows_affected = done.row_count;
                    }

                    // Stop when we receive a DONE token without the MORE flag
                    if !done.has_more() {
                        break;
                    }
                }
                Tokens::Error(error_token) => {
                    info!(?error_token);
                    collected_errors.push(self.record_error_token(&error_token));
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
                    info!("Unexpected token during bulk load: {:?}", token);
                    self.abort_mars_batch_env_if_dirty();
                    return Err(UsageError(format!(
                        "Unexpected token while executing bulk load: {token:?}"
                    )));
                }
            }
        }

        if !collected_errors.is_empty() {
            self.abort_mars_batch_env_if_dirty();
            return Err(crate::error::Error::from_sql_errors(collected_errors));
        }

        self.commit_mars_batch_env_if_dirty();
        Ok(rows_affected)
    }

    /// Sends a SQL batch and consumes the response without expecting column metadata.
    /// This is used for commands that don't return result sets (DML statements, etc.).
    ///
    /// Returns the DONE token row count. Its only caller (the INSERT BULK preamble)
    /// discards it; see `consume_done_token` for why the count is informational.
    /// The caller holds the transaction stamp, which bulk load keeps through its
    /// data message.
    pub(super) async fn send_batch_and_consume_response(
        &mut self,
        sql_command: String,
        timeout_sec: Option<u32>,
        operation_deadline: Option<Instant>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<u64> {
        let batch = SqlBatch::new(sql_command, &self.execution_context);
        // Arm the bulk-load obligation before dispatch so committing the
        // INSERT BULK EOM packet atomically marks `awaiting_bulk_load = true`
        // (MS-TDS 2.2.6.1), before any response token is parsed.
        if let Some(net) = self.transport.as_network_mut() {
            net.set_pending_bulk_load_preamble(true);
        }
        let mut packet_writer =
            batch.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        packet_writer.set_operation_deadline(operation_deadline);
        let serialize_result = batch.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        if let Some(net) = self.transport.as_network_mut() {
            net.set_pending_bulk_load_preamble(false);
        }
        let send_attempted = message.send_attempted();
        if let Err(error) = self.finish_send(serialize_result, message).await {
            if send_attempted
                && self
                    .transport
                    .as_network()
                    .is_some_and(|net| net.awaiting_bulk_load())
            {
                self.retire_after_ambiguous_bulk_preamble(&error);
            }
            return Err(error);
        }

        // Consume the response
        if let Some(deadline) = operation_deadline {
            self.remaining_request_timeout =
                Some(deadline.saturating_duration_since(tokio::time::Instant::now().into_std()));
        }
        match self.consume_done_token().await {
            Ok(rows_affected) => Ok(rows_affected),
            Err(error @ crate::error::Error::SqlServerError { .. }) => {
                // Confirmed server rejection through final DONE: SQL Server is
                // not waiting for bulk data. Fatal SQL errors already retired
                // the connection in `record_error_token`.
                if let Some(net) = self.transport.as_network_mut() {
                    net.clear_awaiting_bulk_load();
                }
                Err(error)
            }
            Err(error) => {
                if !self.take_settled_drain_interruption(&error) {
                    // Ambiguous preamble failure (e.g. unexpected token + DONE
                    // in a fully buffered EOM packet, unpaired DONE_ERROR, or
                    // unsettled timeout): SQL Server may still be waiting for
                    // BulkLoad data, so fail closed on primary, child, and
                    // non-MARS connections alike.
                    self.retire_after_ambiguous_bulk_preamble(&error);
                }
                Err(error)
            }
        }
    }

    fn retire_after_ambiguous_bulk_preamble(&mut self, error: &crate::error::Error) {
        self.transport.mark_known_dead();
        if let Some(mars) = &self.mars {
            mars.mark_unrecoverable();
        }
        if !Self::drain_failure_lost_the_transport(error) {
            self.recovery_context.session_recovery_negotiated = false;
        }
    }
}
