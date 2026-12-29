// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! EXPERIMENT (sync spike, do not merge): executes a single-packet SQL batch
//! or `sp_execute` and positions on its first result without polling a future,
//! on a connection that does blocking I/O. Anything the spike does not cover is
//! left to the async entry points, before any state changes (`NotStarted`) or,
//! once the request is on the wire, with the response unread (`Sent`).

use super::*;
use crate::connection::transport::network_transport::TransportSslHandler;
use crate::io::packet_writer::TdsPacketWriterUnchecked;
use crate::io::reader_writer::NetworkWriter;
use crate::message::headers::{
    TdsHeaders, TransactionDescriptorHeader, encode_transaction_headers,
};
use async_trait::async_trait;

/// What a synchronous execute attempt did.
pub enum SyncExec {
    /// Nothing was sent and the client is unchanged; run the async entry point
    /// with the parameters handed back.
    NotStarted(Vec<RpcParameter>),
    /// The request is on the wire; finish with
    /// [`position_after_sync_send`](TdsClient::position_after_sync_send).
    Sent,
    /// Positioned on the first result, or failed, without polling a future.
    Done(TdsResult<StatementResult>),
}

/// Holds a request while it is built, so building commits nothing to the
/// connection: it never sends, and takes no reset from the transport.
struct ScratchWriter(u32);

#[async_trait]
impl NetworkWriter for ScratchWriter {
    async fn send(&mut self, _data: &[u8]) -> TdsResult<()> {
        Err(crate::error::Error::ImplementationError(
            "a sync spike request outgrew its packet".to_string(),
        ))
    }

    fn packet_size(&self) -> u32 {
        self.0
    }

    fn get_encryption_setting(&self) -> NegotiatedEncryptionSetting {
        NegotiatedEncryptionSetting::NoEncryption
    }

    fn note_reset_dispatched(&mut self) {}

    fn take_reset_dispatched(&mut self) -> bool {
        false
    }
}

#[async_trait]
impl TransportSslHandler for ScratchWriter {
    async fn enable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }

    async fn disable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
}

impl TdsClient {
    /// [`execute`](Self::execute) of `sql` as one SQL batch packet, positioned
    /// on its first result without polling a future when the response starts
    /// with the cached COLMETADATA.
    pub fn try_execute_blocking(&mut self, sql: &str, options: ExecuteOptions<'_>) -> SyncExec {
        let ExecuteOptions {
            timeout,
            cancel,
            column_encryption,
            on_error,
        } = options;
        if !self.sync_send_admissible(timeout, cancel) {
            return SyncExec::NotStarted(Vec::new());
        }
        let headers = [TdsHeaders::TransactionDescriptor(
            TransactionDescriptorHeader::from(&self.execution_context),
        )];
        let Some(header_bytes) = encode_transaction_headers(&headers) else {
            debug!(reason = "headers", "sync spike: not started");
            return SyncExec::NotStarted(Vec::new());
        };
        let mut scratch = ScratchWriter(self.transport.as_writer().packet_size());
        let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut scratch, None, None);
        if !writer.has_space(header_bytes.len() + 1) {
            debug!(reason = "no space for headers", "sync spike: not started");
            return SyncExec::NotStarted(Vec::new());
        }
        writer.write_bytes_within_packet(&header_bytes);
        if !writer.try_write_utf16_within_packet(sql) {
            debug!(
                reason = "text outgrows one packet",
                "sync spike: not started"
            );
            return SyncExec::NotStarted(Vec::new());
        }
        let loss = writer.code_page_conversion_loss();
        let Some(packet) = writer.seal_single_packet() else {
            debug!(reason = "unsealable", "sync spike: not started");
            return SyncExec::NotStarted(Vec::new());
        };

        // Committed from here: the prologue of `execute_batch`.
        self.current_command_ce_setting = column_encryption;
        self.begin_sync_command();
        self.batch_error_mode = on_error;
        self.remaining_request_timeout = None;
        self.cancel_handle = cancel.map(CancelHandle::child_handle);
        self.transport.reset_reader();
        if let Err(error) = self.send_sync_packet(packet, loss) {
            return SyncExec::Done(Err(error));
        }
        self.try_position_blocking()
    }

    /// [`execute_prepared`](Self::execute_prepared) of a statement this session
    /// already prepared, as one `sp_execute` packet, positioned on its first
    /// result without polling a future when the response starts with the
    /// cached COLMETADATA.
    pub fn try_execute_prepared_blocking(
        &mut self,
        statement: &PreparedStatement,
        named_params: Vec<RpcParameter>,
        options: ExecuteOptions<'_>,
    ) -> SyncExec {
        let ExecuteOptions {
            timeout,
            cancel,
            column_encryption,
            on_error: _,
        } = options;
        let Some(handle) = statement
            .id
            .and_then(|id| self.prepared_handles.get(&id).copied())
        else {
            return SyncExec::NotStarted(named_params);
        };
        if !self.sync_send_admissible(timeout, cancel)
            || RpcParameter::reject_data_at_exec(named_params.iter()).is_err()
        {
            return SyncExec::NotStarted(named_params);
        }
        let previous = std::mem::replace(&mut self.current_command_ce_setting, column_encryption);
        let ineligible = self.should_encrypt_parameters()
            || self
                .ensure_parameter_features_supported(named_params.iter())
                .is_err();
        self.current_command_ce_setting = previous;
        if ineligible {
            return SyncExec::NotStarted(named_params);
        }

        let binding = statement.value_binding(&named_params);
        let collation = self.negotiated_settings.database_collation;
        let handle_parameter =
            RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(handle)));
        let mut rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::Execute),
            Some(vec![handle_parameter]),
            Some(named_params),
            &collation,
            &self.execution_context,
        )
        .with_value_binding(binding);
        let mut scratch = ScratchWriter(self.transport.as_writer().packet_size());
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut scratch, None, None);
        if !rpc.try_write_single_command_within_packet(&mut writer) {
            return SyncExec::NotStarted(rpc.named_parameters.take().unwrap_or_default());
        }
        let output_names = rpc.output_names_by_ordinal(std::iter::empty());
        drop(rpc);
        let loss = writer.code_page_conversion_loss();
        let Some(packet) = writer.seal_single_packet() else {
            return SyncExec::Done(Err(crate::error::Error::ImplementationError(
                "a sync spike RPC could not be sealed after it was written".to_string(),
            )));
        };

        // Committed from here: `execute_prepared`, then `execute_sp_execute`.
        self.begin_sync_command();
        self.current_command_ce_setting = column_encryption;
        self.remaining_request_timeout = None;
        self.cancel_handle = cancel.map(CancelHandle::child_handle);
        self.transport.reset_reader();
        self.output_names_by_ordinal = output_names;
        if let Err(error) = self.send_sync_packet(packet, loss) {
            return SyncExec::Done(Err(error));
        }
        self.try_position_blocking()
    }

    /// Finishes positioning after [`SyncExec::Sent`], as the async entry point
    /// would have after its send.
    pub async fn position_after_sync_send(&mut self) -> TdsResult<StatementResult> {
        self.position_on_first_result().await
    }

    /// Whether the request can be sent synchronously, decided before any
    /// state changes. Mirrors where `check_connection` admits without
    /// recovering; every other outcome is the async path's to produce.
    fn sync_send_admissible(
        &mut self,
        timeout: Option<u32>,
        cancel: Option<&CancelHandle>,
    ) -> bool {
        let declined = |reason: &'static str| {
            debug!(reason, "sync spike: not started");
            false
        };
        if self.command_is_busy() {
            return declined("busy");
        }
        if timeout.is_some_and(|seconds| seconds > 0) {
            return declined("timeout");
        }
        if cancel.is_some_and(|handle| handle.cancel_token.is_cancelled()) {
            return declined("cancelled");
        }
        if self.reset_pending() {
            return declined("reset pending");
        }

        #[cfg(test)]
        if self.reconnect_elapsed_for_test.is_some() {
            return false;
        }
        #[cfg(feature = "test-util")]
        if self.reset_ack_filter.is_some() {
            return false;
        }
        match self.transport.blocking_network() {
            None => return declined("not blocking I/O"),
            Some(network) if network.has_pending_reset() => return declined("reset armed"),
            Some(_) => {}
        }
        // Includes an abandoned transaction-manager response, which
        // `check_connection` settles by retiring the transport.
        if self.is_connection_dead() {
            return declined("known dead");
        }
        if self.recovery_allowed() && self.connection_found_dead() {
            return declined("dead, recovery allowed");
        }
        true
    }

    /// The command boundary and the admitting path of `check_connection`.
    fn begin_sync_command(&mut self) {
        self.begin_command();
        self.settle_abandoned_reset_verification();
        self.settle_abandoned_transaction_response();
        self.reset_statement_walk_state();
        self.admit(Duration::ZERO);
    }

    /// Sends the sealed request, as `finish_send` completes a successful one.
    /// A failed write leaves the stream mid-packet, so the request is retired.
    fn send_sync_packet(
        &mut self,
        packet: &[u8],
        code_page_conversion_loss: bool,
    ) -> TdsResult<()> {
        let result = match self.transport.blocking_network() {
            Some(network) => network.send_blocking(packet),
            None => Err(crate::error::Error::ImplementationError(
                "the connection left blocking I/O mid-request".to_string(),
            )),
        };
        if let Err(error) = result {
            self.mark_failed_request_dead();
            self.transport.abort_transport();
            return Err(error);
        }
        self.code_page_conversion_loss = code_page_conversion_loss;
        self.discarding_response = false;
        Ok(())
    }

    /// `position_on_first_result` for a response that begins with the cached
    /// COLMETADATA; anything else is left unread for it ([`SyncExec::Sent`]).
    fn try_position_blocking(&mut self) -> SyncExec {
        // A pre-cancelled read takes its ATTENTION settlement path.
        if self
            .cancel_handle
            .as_ref()
            .is_some_and(|handle| handle.cancel_token.is_cancelled())
        {
            return SyncExec::Sent;
        }
        let column_encryption = self.negotiated_settings.is_column_encryption_supported();
        let classification_possible = self.transport.may_receive_data_classification();
        let Some(network) = self.transport.blocking_network() else {
            return SyncExec::Sent;
        };
        let metadata = match network
            .try_take_cached_colmetadata_blocking(column_encryption, classification_possible)
        {
            Ok(Some(metadata)) => metadata,
            Ok(None) => {
                debug!("sync spike: the response needs the parser");
                return SyncExec::Sent;
            }
            Err(error) => {
                let error = self.fail_read(error);
                return SyncExec::Done(Err(self.end_walk_on_read_error(error)));
            }
        };
        let metadata = match self.accept_response_token(None, Ok(Tokens::ColMetadata(metadata))) {
            Ok(Tokens::ColMetadata(metadata)) => metadata,
            Ok(_) => unreachable!("accept_response_token returns the token it was given"),
            Err(error) => return SyncExec::Done(Err(self.end_walk_on_read_error(error))),
        };
        // `read_result_set_classification` finding no DATACLASSIFICATION,
        // then the ColMetadata arm of `advance_to_result_boundary_inner`.
        self.current_data_classification = None;
        self.current_result_set_has_been_read_till_end = false;
        self.current_result_ended_with_done_in_proc = false;
        self.last_rows_affected = -1;
        self.dml_result_counts.clear();
        self.last_result_row_count = None;
        self.failed_statement_done_pending = false;
        self.statement_error_completion_pending = false;
        SyncExec::Done(Ok(
            self.apply_result_boundary(ResultBoundaryKind::RowSet(metadata))
        ))
    }
}
