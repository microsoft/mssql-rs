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
        if self.command_is_busy() {
            return Err(UsageError(ALREADY_EXECUTING_ERROR.to_string()));
        }

        self.begin_command();
        let reconnect_elapsed = self
            .check_connection(timeout_sec, cancel_handle, true, operation_deadline)
            .await?;
        let budget = Self::deduct_timeout(timeout_sec, reconnect_elapsed);
        let resolved = budget.into_timeout()?;
        let timeout_sec = resolved.seconds();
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

        // STEP 2: Send INSERT BULK command and consume response
        // Use the filtered metadata so the command only references mapped columns
        if self.negotiated_settings.vector_version() < 2
            && mapped_column_metadata.iter().any(|column| {
                column.sql_type == crate::datatypes::bulk_copy_metadata::SqlDbType::Vector
                    && column.scale == crate::datatypes::sqldatatypes::VectorBaseType::Float16 as u8
            })
        {
            return Err(crate::error::Error::VectorVersionUnsupported {
                version: self.negotiated_settings.vector_version(),
                operation: crate::error::VectorOperation::BulkCopy,
            });
        }
        let insert_bulk_command =
            build_insert_bulk_command(&table_name, &mapped_column_metadata, &options)?;
        self.send_batch_and_consume_response(
            insert_bulk_command,
            timeout_sec,
            operation_deadline,
            cancel_handle,
        )
        .await?;

        // STEP 3: Create streaming writer and begin
        let default_collation = self.get_collation();

        // Always Encrypted: when column encryption is negotiated and enabled,
        // resolve the plaintext CEK for each encrypted destination column so the
        // writer can encrypt row values and emit the encrypted COLMETADATA.
        //
        // With `allow_encrypted_value_modifications`, the caller supplies
        // ciphertext directly, so we skip CEK resolution entirely and let the
        // writer pass those values through verbatim.
        let has_encrypted_columns = mapped_column_metadata.iter().any(|c| c.is_encrypted);
        let encrypt_bulk_copy = self.should_encrypt_bulk_copy() && has_encrypted_columns;
        let passthrough_ciphertext =
            encrypt_bulk_copy && options.allow_encrypted_value_modifications;

        let plaintext_ceks: Vec<Option<std::sync::Arc<zeroize::Zeroizing<Vec<u8>>>>> =
            if encrypt_bulk_copy && !passthrough_ciphertext {
                use crate::security::keystore::decrypt_cek;

                let (providers, cek_cache, trusted_key_paths) = {
                    let client_context =
                        self.recovery_context
                            .client_context
                            .as_ref()
                            .ok_or_else(|| {
                                crate::error::Error::ColumnEncryptionError(
                                    "Cannot encrypt bulk copy values without a client context"
                                        .to_string(),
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
        let send_incomplete = writer.take_message().send_incomplete();
        drop(writer);
        let rows_written = match write_result {
            Ok(rows_written) => rows_written,
            Err(original_error) => {
                if send_incomplete {
                    // Neither ATTENTION nor TLS shutdown is safe after a
                    // partially written packet.
                    self.retire_without_writing();
                } else {
                    let attention_timeout = Duration::from_secs(ATTENTION_TIMEOUT_SECONDS);
                    let _ = self.send_attention_with_timeout(attention_timeout).await;
                }
                return Err(original_error);
            }
        };

        // STEP 5: Drain the server response for error handling and INFO capture.
        if let Some(deadline) = operation_deadline {
            self.remaining_request_timeout =
                Some(deadline.saturating_duration_since(tokio::time::Instant::now().into_std()));
        }
        // Its returned count is informational only; callers receive the client-side
        // `rows_written` (see the `# Returns` doc and `consume_done_token`).
        self.consume_done_token().await?;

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
        let parser_context = ParserContext::None(());
        let mut rows_affected = 0_u64;
        let mut collected_errors: Vec<SqlErrorInfo> = Vec::new();

        loop {
            let token = self
                .next_response_token(&parser_context)
                .await
                .map_err(|error| self.retire_failed_bulk_drain(error, &mut collected_errors))?;
            let ends_response = Self::ends_response(&token);

            match token {
                Tokens::Done(done) | Tokens::DoneProc(done) | Tokens::DoneInProc(done) => {
                    info!("Done token: {:?}", done);

                    if done.has_error() && collected_errors.is_empty() {
                        if !ends_response {
                            // The rest of the response is unread. Drop the stream,
                            // not just the dead flag: `get_dtc_address` sends
                            // without checking it and would read those tokens as
                            // its own reply.
                            self.transport.abort_transport();
                        }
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

                    if ends_response {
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
                    if env_change.sub_type == EnvChangeTokenSubType::ResetConnection {
                        self.on_reset_connection_ack();
                    }
                    if let Err(error) = self
                        .execution_context
                        .capture_change_property(&env_change, &mut self.negotiated_settings)
                    {
                        return Err(self.retire_failed_bulk_drain(error, &mut collected_errors));
                    }
                    continue;
                }
                Tokens::SessionState(session_state) => {
                    if let Err(error) = self.recovery_context.process_session_state(&session_state)
                    {
                        return Err(self.retire_failed_bulk_drain(error, &mut collected_errors));
                    }
                    continue;
                }
                _ => {
                    let kind = Self::token_variant_name(&token);
                    info!(token = kind, "Unexpected token during bulk load");
                    let error = UsageError(format!(
                        "Unexpected token while executing bulk load: {kind}"
                    ));
                    return Err(self.retire_failed_bulk_drain(error, &mut collected_errors));
                }
            }
        }

        if !collected_errors.is_empty() {
            return Err(crate::error::Error::from_sql_errors(collected_errors));
        }

        Ok(rows_affected)
    }

    /// Ends a bulk-load response read that failed before its final DONE. The
    /// rest of the response is unread, so the stream is dropped (see
    /// `retire_after_failed_drain`); `get_dtc_address` would otherwise read it
    /// as its own reply. ERRORs collected before the failure are the request's
    /// outcome, so they outrank the drain failure, except for an
    /// unacknowledged reset: it says the session state the request ran under is
    /// unknown, which callers must be able to tell apart from a statement error.
    /// `consume_transaction_response` applies the same ERROR precedence but
    /// does not yet make that exception (#1253).
    fn retire_failed_bulk_drain(
        &mut self,
        error: crate::error::Error,
        collected_errors: &mut Vec<SqlErrorInfo>,
    ) -> crate::error::Error {
        self.retire_after_failed_read(&error);
        if collected_errors.is_empty()
            || matches!(error, crate::error::Error::ConnectionResetNotAcknowledged)
        {
            return error;
        }
        warn!(
            connection_retired = self.transport.connection_known_dead(),
            error = ?error,
            "Bulk load response drain failed after server errors"
        );
        crate::error::Error::from_sql_errors(std::mem::take(collected_errors))
    }

    /// Sends a SQL batch and consumes the response without expecting column metadata.
    /// This is used for commands that don't return result sets (DML statements, etc.).
    ///
    /// Returns the DONE token row count. Its only caller (the INSERT BULK preamble)
    /// discards it; see `consume_done_token` for why the count is informational.
    pub(super) async fn send_batch_and_consume_response(
        &mut self,
        sql_command: String,
        timeout_sec: Option<u32>,
        operation_deadline: Option<Instant>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<u64> {
        let batch = SqlBatch::new(sql_command, &self.execution_context);
        let mut packet_writer =
            batch.create_packet_writer(self.transport.as_writer(), timeout_sec, cancel_handle);
        packet_writer.set_operation_deadline(operation_deadline);
        let serialize_result = batch.serialize(&mut packet_writer).await;
        let message = packet_writer.suspend();
        self.finish_send(serialize_result, message).await?;

        // Consume the response
        if let Some(deadline) = operation_deadline {
            self.remaining_request_timeout =
                Some(deadline.saturating_duration_since(tokio::time::Instant::now().into_std()));
        }
        self.consume_done_token().await
    }
}
