// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use async_trait::async_trait;
use tracing::debug;

use crate::{
    connection::execution_context::ExecutionContext,
    core::TdsResult,
    datatypes::encoder::GenericEncoder,
    error::{Error, TvpParameterRef},
    io::packet_writer::{PacketWriter, TdsPacketWriter, TdsPacketWriterUnchecked},
    message::messages::PacketType,
    token::tokens::SqlCollation,
};

use super::{
    headers::{TdsHeaders, TransactionDescriptorHeader},
    messages::Request,
    parameters::rpc_parameters::RpcParameter,
};
use crate::message::headers::write_headers;

pub(crate) const PROC_ID_SWITCH: u16 = 0xffff;
// PROC_ID_SWITCH, the procedure id and the option flags.
const PROC_ID_LEN: usize = 6;
// [MS-TDS] 2.2.6.6 limits ProcName to 1046 bytes, encoded as US_VARCHAR.
const MAX_PROC_NAME_UTF16_UNITS: u16 = 523;
/// TDS 7.2+ delimiter between RPC requests carried in one RPC message.
pub(crate) const RPC_BATCH_DELIMITER: u8 = 0xff;

#[repr(u8)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum ProcOptions {
    None = 0x00,
    #[allow(dead_code)]
    // This option is not implemented yet, but may be used in the future for forcing metadata recompile on the server.
    WithRecompile = 0x01,
    #[allow(dead_code)]
    // This option is not implemented yet, but may be used in the future for RPCs that do not require metadata to be sent.
    NoMetadata = 0x02,
    #[allow(dead_code)]
    // This option is not implemented yet, but may be used in the future for RPCs that can reuse metadata from a previous RPC.
    ReuseMetadata = 0x04,
}

/// Enum representing the different types of RPCs
/// that can be sent to the server.
pub(crate) enum RpcType {
    Named(String),
    ProcId(RpcProcs),
}

/// How an RPC sends the values in its `named_parameters`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ValueBinding {
    /// With their names; the server matches each one to its declaration.
    #[default]
    ByName,
    /// With zero-length names, so the server binds them by ordinal.
    ///
    /// Valid only when the values follow the order of the `@params`
    /// declaration. That holds for any `sp_executesql` or `sp_prepexec` whose
    /// declaration is built from the same list. SQL Server matches named
    /// values to the declaration in time quadratic in the parameter count;
    /// msodbcsql sends these values unnamed (`AddRPCUserParameters`).
    ByOrdinal,
}

/// The RPC ordinal and declared name of each output value among `values`,
/// whose first element has RPC ordinal `first_ordinal`.
///
/// SQL Server returns an output value bound by ordinal with an empty name
/// and this ordinal, which counts every parameter of the RPC.
pub(crate) fn output_names_by_ordinal<'p>(
    first_ordinal: usize,
    values: impl IntoIterator<Item = &'p RpcParameter>,
) -> Vec<(u16, String)> {
    values
        .into_iter()
        .enumerate()
        .filter(|(_, value)| value.is_output())
        .filter_map(|(index, value)| {
            Some((
                u16::try_from(first_ordinal + index).ok()?,
                value.name.clone()?,
            ))
        })
        .collect()
}

/// Writes one of an RPC's named-parameter values, unnamed under
/// [`ValueBinding::ByOrdinal`]. The streamed write uses it for materialized
/// values after a data-at-execution one.
pub(crate) async fn write_rpc_value(
    parameter: &RpcParameter,
    packet_writer: &mut PacketWriter<'_>,
    db_collation: &SqlCollation,
    binding: ValueBinding,
    encoder: &GenericEncoder,
) -> TdsResult<()> {
    parameter
        .serialize(
            packet_writer,
            db_collation,
            binding == ValueBinding::ByOrdinal,
            encoder,
        )
        .await
        .map_err(|error| {
            error.with_tvp_parameter_context(parameter.tvp_parameter_ref(TvpParameterRef::Name(
                parameter.name.as_deref().unwrap_or("unnamed").to_string(),
            )))
        })
}

impl<'a> SqlRpc<'a> {
    pub fn new(
        rpc_type: RpcType,
        positional_parameters: Option<Vec<RpcParameter>>,
        named_parameters: Option<Vec<RpcParameter>>,
        db_collation: &'a SqlCollation,
        execution_context: &ExecutionContext,
    ) -> Self {
        let transaction_descriptor_header: TransactionDescriptorHeader = execution_context.into();

        Self {
            rpc_type,
            headers: Vec::from([transaction_descriptor_header.into()]),
            positional_parameters,
            named_parameters,
            db_collation,
            proc_options: ProcOptions::None,
            value_binding: ValueBinding::ByName,
        }
    }

    pub(crate) fn with_value_binding(mut self, binding: ValueBinding) -> Self {
        self.value_binding = binding;
        self
    }

    pub(crate) fn value_binding(&self) -> ValueBinding {
        self.value_binding
    }

    /// See [`output_names_by_ordinal`]. `trailing` are the values a streamed
    /// RPC writes after its prefix.
    pub(crate) fn output_names_by_ordinal<'p>(
        &'p self,
        trailing: impl IntoIterator<Item = &'p RpcParameter>,
    ) -> Vec<(u16, String)> {
        if self.value_binding == ValueBinding::ByName {
            return Vec::new();
        }
        output_names_by_ordinal(
            self.positional_parameters.as_ref().map_or(0, Vec::len),
            self.named_parameters.iter().flatten().chain(trailing),
        )
    }

    pub(crate) fn new_batch_command(
        rpc_type: RpcType,
        positional_parameters: Option<Vec<RpcParameter>>,
        named_parameters: Option<Vec<RpcParameter>>,
        db_collation: &'a SqlCollation,
        execution_context: &ExecutionContext,
        first: bool,
    ) -> Self {
        let headers = if first {
            Vec::from([TransactionDescriptorHeader::from(execution_context).into()])
        } else {
            Vec::new()
        };
        Self {
            rpc_type,
            headers,
            positional_parameters,
            named_parameters,
            db_collation,
            proc_options: ProcOptions::None,
            value_binding: ValueBinding::ByName,
        }
    }

    /// Validates every parameter before the message writes anything.
    ///
    /// `PacketWriter` sends on overflow, so once serialization starts a later
    /// parameter's invalid value can only be reported after earlier bytes have
    /// already left. Running the checks first keeps locally-invalid input a
    /// local failure instead of a half-sent RPC needing cancel-and-drain.
    ///
    /// SCOPE: this covers one RPC message. In a *batched* prepared execution
    /// each row is its own command, appended to a shared writer by
    /// `serialize_batch_command`, so this runs per command and a later row's
    /// invalid parameter is still reported after earlier rows have flushed -
    /// `finish_send` retracts the request in that case. Closing that would
    /// mean validating every row before the first is written, which the
    /// streaming row iterator does not allow without materializing the whole
    /// batch. The batch path already aborts mid-batch the same way for
    /// `reject_data_at_exec` and the ForceColumnEncryption check
    /// (`tds_client.rs`), so this shares an existing property rather than
    /// adding one; tracked in AB#48248.
    fn validate_parameters(&self) -> TdsResult<()> {
        for parameter in self.positional_parameters.iter().flatten() {
            parameter.validate_before_send(self.db_collation)?;
        }
        for parameter in self.named_parameters.iter().flatten() {
            // An unnamed value here would be missing from the `@params`
            // declaration, so binding by ordinal would shift every later value.
            if parameter.name.is_none() {
                return Err(Error::UsageError(
                    "Named RPC parameters must have a name.".to_string(),
                ));
            }
            parameter.validate_named_before_send(self.db_collation)?;
        }
        Ok(())
    }

    async fn write_positional_parameters(
        &self,
        packet_writer: &mut PacketWriter<'_>,
    ) -> TdsResult<()> {
        // Implement the logic for writing positional parameters
        // Example: Write a placeholder implementation
        if let Some(positional_parameters) = &self.positional_parameters {
            let encoder = GenericEncoder::new();
            for (index, parameter) in positional_parameters.iter().enumerate() {
                if let Err(error) = parameter
                    .serialize(packet_writer, self.db_collation, true, &encoder)
                    .await
                {
                    return Err(error.with_tvp_parameter_context(
                        parameter.tvp_parameter_ref(TvpParameterRef::RpcPosition(index + 1)),
                    ));
                }
            }
        } else {
            debug!("Positional parameters are None, skipping serialization.");
        }
        Ok(())
    }

    async fn write_named_parameters(&self, packet_writer: &mut PacketWriter<'_>) -> TdsResult<()> {
        if let Some(parameters) = &self.named_parameters {
            let by_ordinal = self.value_binding == ValueBinding::ByOrdinal;
            let encoder = GenericEncoder::new();
            for parameter in parameters {
                // Ordinal values are written positionally; nesting the async
                // serializer per value costs more than the write itself.
                if by_ordinal
                    && parameter
                        .try_write_positional_within_packet(packet_writer, self.db_collation)
                {
                    continue;
                }
                write_rpc_value(
                    parameter,
                    packet_writer,
                    self.db_collation,
                    self.value_binding,
                    &encoder,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Serializes the RPC up to and including all fully-materialized
    /// parameters, but does **not** send the terminating `finalize` packet.
    ///
    /// Used by the incremental (streamed) PLP write path: the caller writes the
    /// header, proc, positional parameters and the named values before the
    /// first data-at-execution one here, then appends the remaining values in
    /// order - streamed ones chunk-by-chunk - before calling `finalize` itself.
    /// For the normal atomic send, use [`serialize`], which wraps this and then
    /// finalizes.
    pub(crate) async fn serialize_prefix<'s, 'b>(
        &'s self,
        packet_writer: &'s mut PacketWriter<'b>,
    ) -> TdsResult<()>
    where
        'b: 's,
    {
        self.validate_parameters()?;
        write_headers(&self.headers, packet_writer).await?;
        self.write_proc(packet_writer).await?;
        self.write_positional_parameters(packet_writer).await?;
        self.write_named_parameters(packet_writer).await?;
        Ok(())
    }

    /// Serializes one command inside an RPC batch.
    ///
    /// The first command owns the message's `ALL_HEADERS`; later commands are
    /// introduced by the TDS 7.2+ `0xff` RPC delimiter and contain only their
    /// procedure and parameters. The caller finalizes the packet writer once
    /// after the last command.
    pub(crate) async fn serialize_batch_command(
        &self,
        packet_writer: &mut PacketWriter<'_>,
        first: bool,
    ) -> TdsResult<()> {
        self.validate_parameters()?;
        if first {
            write_headers(&self.headers, packet_writer).await?;
        } else {
            packet_writer.write_byte_async(RPC_BATCH_DELIMITER).await?;
        }
        self.write_proc(packet_writer).await?;
        self.write_positional_parameters(packet_writer).await?;
        self.write_named_parameters(packet_writer).await
    }

    /// Writes a non-first batch command without awaiting when its exact
    /// encoded length ends strictly before the packet boundary; otherwise
    /// returns `false` having written nothing.
    ///
    /// Below the boundary the async path cannot flush, so it changes only
    /// buffer bytes. The bound is strict because an exact fill is flushed at
    /// different points by different async primitives, which decides whether
    /// `finalize` sends a header-only EOM. Each parameter is encoded once and
    /// written while checking that bound; a parameter that is ineligible or
    /// would reach the boundary rewinds the whole command.
    #[cfg(test)]
    pub(crate) fn try_write_batch_command_within_packet(
        &self,
        packet_writer: &mut PacketWriter<'_>,
        first: bool,
    ) -> TdsResult<bool> {
        let RpcType::ProcId(proc) = self.rpc_type else {
            return Ok(false);
        };
        let Some(parameters) = &self.positional_parameters else {
            return Ok(false);
        };
        if self
            .named_parameters
            .as_ref()
            .is_some_and(|parameters| !parameters.is_empty())
        {
            return Ok(false);
        }
        let wrote = Self::try_write_proc_command_within_packet(
            proc,
            self.proc_options,
            None,
            parameters,
            self.db_collation,
            packet_writer,
            first,
        );
        if wrote {
            debug_assert!(
                self.validate_parameters().is_ok(),
                "inline-eligible positional parameters must satisfy preflight validation"
            );
        }
        Ok(wrote)
    }

    /// Fast path for a non-first `sp_execute` batch row that fits strictly
    /// within the current packet, writing `handle_parameter` ahead of
    /// `parameters` without shifting the caller's vector or constructing a
    /// [`SqlRpc`].
    pub(crate) fn try_write_sp_execute_batch_within_packet(
        handle_parameter: &RpcParameter,
        parameters: &[RpcParameter],
        db_collation: &SqlCollation,
        packet_writer: &mut PacketWriter<'_>,
        first: bool,
    ) -> bool {
        Self::try_write_proc_command_within_packet(
            RpcProcs::Execute,
            ProcOptions::None,
            Some(handle_parameter),
            parameters,
            db_collation,
            packet_writer,
            first,
        )
    }

    fn try_write_proc_command_within_packet(
        proc: RpcProcs,
        proc_options: ProcOptions,
        leading: Option<&RpcParameter>,
        parameters: &[RpcParameter],
        db_collation: &SqlCollation,
        packet_writer: &mut PacketWriter<'_>,
        first: bool,
    ) -> bool {
        if first || !packet_writer.has_space(1 + PROC_ID_LEN + 1) {
            return false;
        }
        let start = packet_writer.position();
        packet_writer.write_bytes_within_packet(&[RPC_BATCH_DELIMITER]);
        packet_writer.write_bytes_within_packet(&Self::encode_proc_id(proc, proc_options));
        if let Some(leading) = leading
            && !leading.try_write_positional_within_packet(packet_writer, db_collation)
        {
            packet_writer.rewind_within_packet(start);
            return false;
        }
        for parameter in parameters {
            if !parameter.try_write_positional_within_packet(packet_writer, db_collation) {
                packet_writer.rewind_within_packet(start);
                return false;
            }
        }
        // Every `rpc_inline`-eligible parameter has already passed its wire
        // bounds (length, ASCII/raw narrow bytes, non-PLP, non-LOB, non-UDT,
        // non-variant, non-vector), so `validate_before_send` is guaranteed
        // `Ok(())` without re-cloning or re-encoding narrow strings.
        debug_assert!(
            leading
                .into_iter()
                .chain(parameters.iter())
                .all(|parameter| parameter.validate_before_send(db_collation).is_ok()),
            "inline-eligible positional parameters must satisfy preflight validation"
        );
        debug_assert!(packet_writer.has_space(1));
        true
    }

    fn proc_id_bytes(&self, proc: RpcProcs) -> [u8; PROC_ID_LEN] {
        Self::encode_proc_id(proc, self.proc_options)
    }

    fn encode_proc_id(proc: RpcProcs, proc_options: ProcOptions) -> [u8; PROC_ID_LEN] {
        let switch = PROC_ID_SWITCH.to_le_bytes();
        let id = i16::from(proc.get_u8_value()).to_le_bytes();
        let options = (proc_options as i16).to_le_bytes();
        [switch[0], switch[1], id[0], id[1], options[0], options[1]]
    }

    async fn write_proc(&self, packet_writer: &mut PacketWriter<'_>) -> TdsResult<()> {
        match &self.rpc_type {
            RpcType::Named(stored_proc_name) => {
                let name_len = u16::try_from(stored_proc_name.encode_utf16().count())
                    .ok()
                    .filter(|&len| len <= MAX_PROC_NAME_UTF16_UNITS)
                    .ok_or_else(|| {
                        Error::UsageError(format!(
                            "RPC procedure name exceeds {MAX_PROC_NAME_UTF16_UNITS} UTF-16 code units."
                        ))
                    })?;
                packet_writer.write_u16_async(name_len).await?;
                packet_writer
                    .write_string_unicode_async(stored_proc_name.as_str())
                    .await?;
            }
            RpcType::ProcId(proc) => {
                return packet_writer
                    .write_fixed_bytes(&self.proc_id_bytes(*proc))
                    .await;
            }
        }
        packet_writer
            .write_i16_async(self.proc_options as i16)
            .await?;
        Ok(())
    }
}

/// Well-known SQL Server system stored-procedure IDs used by the TDS RPC
/// message.
///
/// These correspond to the procedure-ID shortcut in the RPC request header,
/// avoiding the overhead of sending the procedure name as a string.
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub enum RpcProcs {
    Cursor = 1,
    CursorOpen = 2,
    CursorPrepare = 3,
    CursorExecute = 4,
    CursorPrepExec = 5,
    CursorUnprepare = 6,
    CursorFetch = 7,
    CursorOption = 8,
    CursorClose = 9,
    ExecuteSql = 10,
    Prepare = 11,
    Execute = 12,
    PrepExec = 13,
    PrepExecRpc = 14,
    Unprepare = 15,
}

impl RpcProcs {
    fn get_u8_value(&self) -> u8 {
        *self as u8
    }
}

pub(crate) struct SqlRpc<'param> {
    pub headers: Vec<TdsHeaders>,
    pub rpc_type: RpcType,
    pub positional_parameters: Option<Vec<RpcParameter>>,
    pub named_parameters: Option<Vec<RpcParameter>>,
    pub db_collation: &'param SqlCollation,
    pub proc_options: ProcOptions,
    value_binding: ValueBinding,
}

#[async_trait]
impl Request for SqlRpc<'_> {
    fn packet_type(&self) -> PacketType {
        PacketType::RpcRequest
    }

    async fn serialize<'a, 'b>(&'a self, packet_writer: &'a mut PacketWriter<'b>) -> TdsResult<()>
    where
        'b: 'a,
    {
        self.serialize_prefix(packet_writer).await?;
        packet_writer.finalize().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CancelHandle;
    use crate::datatypes::decoder::DecimalParts;
    use crate::datatypes::{sql_string::SqlString, sqltypes::SqlType};
    use crate::io::packet_writer::tests::MockNetworkWriter;
    use crate::message::parameters::rpc_parameters::StatusFlags;
    use futures::executor::block_on;

    fn insert_parameters(row: i32) -> Vec<RpcParameter> {
        [
            SqlType::Int(Some(42)),
            SqlType::Int(Some(row)),
            SqlType::NVarchar(Some(SqlString::from_utf8_string("row-你好-𐐀".into())), 15),
            SqlType::BigInt(Some(i64::from(row) * 1000)),
        ]
        .into_iter()
        .map(|value| RpcParameter::new(None, StatusFlags::NONE, value))
        .collect()
    }

    fn serialize_insert_batch(packet_size: u32) -> Vec<u8> {
        let mut mock = MockNetworkWriter::new(packet_size);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation::default();
        let mut context = ExecutionContext::new();
        context.set_transaction_descriptor(1);
        block_on(async {
            for row in 0..2000 {
                let rpc = SqlRpc::new_batch_command(
                    RpcType::ProcId(RpcProcs::Execute),
                    Some(insert_parameters(row)),
                    None,
                    &collation,
                    &context,
                    row == 0,
                );
                rpc.serialize_batch_command(&mut writer, row == 0)
                    .await
                    .unwrap();
            }
            writer.finalize().await.unwrap();
        });
        drop(writer);
        mock.data
    }

    #[test]
    fn tvp_serialization_error_uses_the_original_odbc_ordinal() {
        let collation = SqlCollation::default();
        let table = SqlType::Table(
            crate::datatypes::sql_tvp::TvpTypeName::new(
                Some("dbo".to_string()),
                "ExampleType".to_string(),
            ),
            Some(crate::datatypes::sql_tvp::TvpTableData::new(
                vec![crate::datatypes::sql_tvp::TvpColumnDef::new(
                    SqlType::Varchar(None, 2),
                )],
                vec![vec![SqlType::Varchar(
                    Some(SqlString::from_utf8_string("too long".to_string())),
                    2,
                )]],
            )),
        );
        let parameter = RpcParameter::new(None, StatusFlags::NONE, table).with_odbc_ordinal(2);
        let context = ExecutionContext::new();
        let rpc = SqlRpc::new(
            RpcType::Named("proc".to_string()),
            Some(vec![parameter]),
            None,
            &collation,
            &context,
        );
        let mut mock = MockNetworkWriter::new(4096);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);

        let error = block_on(rpc.serialize_prefix(&mut writer)).unwrap_err();
        assert!(matches!(
            &error,
            Error::TvpCellSerialization {
                parameter,
                row: 1,
                column: 1,
                ..
            } if parameter == &TvpParameterRef::OdbcOrdinal(2)
        ));
        assert!(
            error
                .to_string()
                .contains("TVP parameter ODBC ordinal 2, row 1, column 1")
        );
    }

    #[test]
    fn prepared_insert_batch_preserves_parameters_across_packet_boundaries() {
        let collation = SqlCollation::default();
        let mut expected = Vec::new();
        for row in 0i32..2000 {
            if row != 0 {
                expected.push(RPC_BATCH_DELIMITER);
            }
            expected.extend([0xff, 0xff, 12, 0, 0, 0]);
            for value in [42, row] {
                expected.extend([0, 0, 0x26, 4, 4]);
                expected.extend(value.to_le_bytes());
            }
            expected.extend([0, 0, 0xe7, 30, 0]);
            expected.extend(collation.info.to_le_bytes());
            expected.push(collation.sort_id);
            let text: Vec<u8> = "row-你好-𐐀"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            expected.extend(u16::try_from(text.len()).unwrap().to_le_bytes());
            expected.extend(text);
            expected.extend([0, 0, 0x26, 8, 8]);
            expected.extend((i64::from(row) * 1000).to_le_bytes());
        }
        for packet_size in [512, 4096, 8000, 16192] {
            let wire = serialize_insert_batch(packet_size);
            let mut remaining = wire.as_slice();
            let mut payload = Vec::new();
            let mut packet_id = 1u8;
            while !remaining.is_empty() {
                assert_eq!(remaining[0], 3);
                assert_eq!(remaining[6], packet_id);
                packet_id = packet_id.wrapping_add(1);
                let length = usize::from(u16::from_be_bytes([remaining[2], remaining[3]]));
                assert!(length <= usize::try_from(packet_size).unwrap());
                assert_eq!(remaining[1], u8::from(length == remaining.len()));
                payload.extend_from_slice(&remaining[8..length]);
                remaining = &remaining[length..];
            }
            let header_len =
                usize::try_from(u32::from_le_bytes(payload[..4].try_into().unwrap())).unwrap();
            assert_eq!(header_len, 22);
            assert_eq!(&payload[10..18], &1u64.to_le_bytes());
            assert_eq!(&payload[header_len..], expected);
        }
    }

    #[test]
    fn named_proc_serializes_utf16_length_and_options() {
        for name in [
            String::new(),
            "dbo.proc".into(),
            "[dbo].[路由]".into(),
            "[dbo].[𐐀proc]".into(),
            "a".repeat(255),
            "a".repeat(256),
            "路".repeat(100),
            "a".repeat(usize::from(MAX_PROC_NAME_UTF16_UNITS)),
            "𐐀".repeat(261) + "a",
        ] {
            let mut mock = MockNetworkWriter::new(4096);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            let collation = SqlCollation::default();
            let rpc = SqlRpc::new(
                RpcType::Named(name.clone()),
                None,
                None,
                &collation,
                &ExecutionContext::new(),
            );
            block_on(rpc.write_proc(&mut writer)).unwrap();
            let mut expected = u16::try_from(name.encode_utf16().count())
                .unwrap()
                .to_le_bytes()
                .to_vec();
            expected.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
            expected.extend([0, 0]);
            assert_eq!(&writer.get_payload().into_inner()[8..], expected);
        }
    }

    #[test]
    fn named_proc_rejects_oversized_names_before_writing() {
        for name in [
            "a".repeat(usize::from(MAX_PROC_NAME_UTF16_UNITS) + 1),
            "𐐀".repeat(262),
            "a".repeat(usize::from(PROC_ID_SWITCH)),
            "a".repeat(usize::from(u16::MAX) + 1),
        ] {
            let mut mock = MockNetworkWriter::new(4096);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            let collation = SqlCollation::default();
            let rpc = SqlRpc::new(
                RpcType::Named(name),
                None,
                None,
                &collation,
                &ExecutionContext::new(),
            );
            let before = writer.get_payload().into_inner();
            assert!(matches!(
                block_on(rpc.write_proc(&mut writer)),
                Err(Error::UsageError(_))
            ));
            assert_eq!(writer.get_payload().into_inner(), before);
            drop(writer);
            assert!(mock.data.is_empty());
        }
    }

    #[test]
    fn named_proc_encoding_is_shared_by_all_serializers() {
        for name in ["[dbo].[路由]".to_owned(), "a".repeat(256)] {
            let collation = SqlCollation::default();
            let mut context = ExecutionContext::new();
            context.set_transaction_descriptor(1);
            let rpc = SqlRpc::new(
                RpcType::Named(name.clone()),
                None,
                None,
                &collation,
                &context,
            );
            let mut expected = Vec::new();
            for route in 0..4 {
                let mut mock = MockNetworkWriter::new(4096);
                let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
                block_on(async {
                    match route {
                        0 => rpc.serialize(&mut writer).await.unwrap(),
                        1 => {
                            rpc.serialize_prefix(&mut writer).await.unwrap();
                            writer.finalize().await.unwrap();
                        }
                        _ => {
                            let first = route == 2;
                            let rpc = SqlRpc::new_batch_command(
                                RpcType::Named(name.clone()),
                                None,
                                None,
                                &collation,
                                &context,
                                first,
                            );
                            rpc.serialize_batch_command(&mut writer, first)
                                .await
                                .unwrap();
                            writer.finalize().await.unwrap();
                        }
                    }
                });
                drop(writer);
                let payload = &mock.data[8..];
                if route == 0 {
                    expected = payload.to_vec();
                } else if route == 3 {
                    assert_eq!(payload[0], RPC_BATCH_DELIMITER);
                    let header_len =
                        usize::try_from(u32::from_le_bytes(expected[..4].try_into().unwrap()))
                            .unwrap();
                    assert_eq!(&payload[1..], &expected[header_len..]);
                } else {
                    assert_eq!(payload, expected);
                }
            }
        }
    }

    #[test]
    fn output_names_by_ordinal_count_leading_and_trailing_parameters() {
        let collation = SqlCollation::default();
        let named = |name: &str, flags| {
            RpcParameter::new(Some(name.to_string()), flags, SqlType::Int(None))
        };
        let build = |binding| {
            SqlRpc::new(
                RpcType::ProcId(RpcProcs::Execute),
                Some(vec![param(SqlType::Int(Some(55)))]),
                Some(vec![
                    named("@P1", StatusFlags::NONE),
                    named("@P2", StatusFlags::BY_REF_VALUE),
                ]),
                &collation,
                &ExecutionContext::new(),
            )
            .with_value_binding(binding)
        };
        let trailing = [named("@P3", StatusFlags::BY_REF_VALUE)];
        assert!(
            build(ValueBinding::ByName)
                .output_names_by_ordinal(&trailing)
                .is_empty()
        );
        assert_eq!(
            build(ValueBinding::ByOrdinal).output_names_by_ordinal(&trailing),
            vec![(2, "@P2".to_string()), (3, "@P3".to_string())]
        );
    }

    #[test]
    fn proc_id_serialization_is_unchanged() {
        let mut mock = MockNetworkWriter::new(4096);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation::default();
        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::ExecuteSql),
            None,
            None,
            &collation,
            &ExecutionContext::new(),
        );
        block_on(rpc.write_proc(&mut writer)).unwrap();
        assert_eq!(
            &writer.get_payload().into_inner()[8..],
            &[0xff, 0xff, 10, 0, 0, 0]
        );
    }

    /// An invalid value on a *later* parameter must fail before the message
    /// writes anything. `PacketWriter` sends on overflow, so once
    /// serialization starts an earlier parameter can already have flushed
    /// whole packets - the error would then arrive as a half-sent RPC needing
    /// cancel-and-drain rather than a local failure.
    ///
    /// Covers a UDT name too long for its B_VARCHAR count, an unsupported
    /// sql_variant inner type, vector metadata, raw NTEXT byte alignment, and
    /// a legacy LOB over 2 GiB - 1 bytes.
    #[test]
    fn an_invalid_later_parameter_sends_nothing() {
        use crate::datatypes::sql_string::EncodingType;
        use crate::datatypes::sql_udt::UdtTypeName;

        #[cfg_attr(not(target_pointer_width = "64"), allow(unused_mut))]
        let mut invalid_values = vec![
            SqlType::Udt(
                UdtTypeName::new(None, None, "c".repeat(256)),
                Some(vec![0x01]),
            ),
            // `sql_variant` cannot carry a UDT; rejected by
            // `validate_variant_inner`, which `write_type_info` only reaches
            // after this parameter's name and flags are already written.
            SqlType::Variant(Box::new(SqlType::Udt(
                UdtTypeName::new(None, None, "Point".to_string()),
                Some(vec![0x01]),
            ))),
            // A vector whose declared dimensions disagree with its value.
            // Reachable from outside this crate - `mssql-py-core` builds these
            // from application input.
            SqlType::Vector(
                Some(
                    crate::datatypes::sql_vector::SqlVector::try_from_f32(vec![1.0, 2.0, 3.0])
                        .expect("three f32 elements is a valid vector"),
                ),
                7,
                crate::datatypes::sqldatatypes::VectorBaseType::Float32,
            ),
            SqlType::NText(Some(SqlString::new(vec![b'a'], EncodingType::Utf16))),
            SqlType::NText(Some(SqlString::new(vec![b'a'], EncodingType::DelayedSet))),
        ];
        // Zero-filled and never read, so its pages stay untouched.
        #[cfg(target_pointer_width = "64")]
        invalid_values.push(SqlType::Image(Some(vec![0; 0x8000_0000])));

        for invalid in invalid_values {
            // First parameter is large enough to overflow the 512-byte packet
            // on its own, so a missing preflight is observable as sent bytes.
            let filler = SqlString::from_utf8_string("x".repeat(600));
            let parameters = vec![
                RpcParameter::new(
                    None,
                    StatusFlags::NONE,
                    SqlType::NVarchar(Some(filler), 4000),
                ),
                RpcParameter::new(None, StatusFlags::NONE, invalid),
            ];

            // Packet size comes from the mock writer, not from
            // `PacketWriter::new` (whose third argument is a timeout).
            let mut mock = MockNetworkWriter::new(512);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            let collation = SqlCollation::default();
            let rpc = SqlRpc::new(
                RpcType::ProcId(RpcProcs::ExecuteSql),
                Some(parameters),
                None,
                &collation,
                &ExecutionContext::new(),
            );

            let result = block_on(rpc.serialize_prefix(&mut writer));
            // `UsageError` for the name/variant rules, `TypeConversionError`
            // for a vector whose declaration disagrees with its value.
            assert!(result.is_err(), "expected the invalid value to be rejected");
            assert!(
                mock.data.is_empty(),
                "no packet may reach the network before every parameter is validated"
            );
        }
    }

    /// The named counterpart: an overlong name on a *later* named parameter
    /// must also fail before anything is written. `serialize` length-checks
    /// the name only on the named path, which is why the preflight splits the
    /// two rather than validating names it will never write.
    #[test]
    fn an_overlong_name_on_a_later_named_parameter_sends_nothing() {
        let filler = SqlString::from_utf8_string("x".repeat(600));
        let parameters = vec![
            RpcParameter::new(
                Some("@ok".to_string()),
                StatusFlags::NONE,
                SqlType::NVarchar(Some(filler), 4000),
            ),
            RpcParameter::new(
                Some(format!("@{}", "n".repeat(0xFF))),
                StatusFlags::NONE,
                SqlType::Int(Some(1)),
            ),
        ];

        let mut mock = MockNetworkWriter::new(512);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation::default();
        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::ExecuteSql),
            None,
            Some(parameters),
            &collation,
            &ExecutionContext::new(),
        );

        let result = block_on(rpc.serialize_prefix(&mut writer));
        assert!(matches!(result, Err(crate::error::Error::UsageError(_))));
        assert!(
            mock.data.is_empty(),
            "no packet may reach the network before every parameter is validated"
        );
    }

    #[test]
    fn an_overlong_encoded_later_parameter_sends_nothing() {
        let parameters = vec![
            RpcParameter::new(
                None,
                StatusFlags::NONE,
                SqlType::NVarchar(Some(SqlString::from_utf8_string("x".repeat(600))), 4000),
            ),
            RpcParameter::new(
                None,
                StatusFlags::NONE,
                SqlType::Varchar(Some(SqlString::from_utf8_string("éé".to_string())), 3),
            ),
        ];

        let mut mock = MockNetworkWriter::new(512);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0x40,
            sort_id: 0,
        };
        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::ExecuteSql),
            Some(parameters),
            None,
            &collation,
            &ExecutionContext::new(),
        );

        assert!(matches!(
            block_on(rpc.serialize_prefix(&mut writer)),
            Err(crate::error::Error::EncodedValueTooLong {
                actual: 4,
                maximum: 3
            })
        ));
        assert!(
            mock.data.is_empty(),
            "encoded length validation must finish before the first packet is sent"
        );
    }

    struct BatchRun {
        result: String,
        wire: Vec<u8>,
        /// Writer position before each command, and whether the fast path took it.
        commands: Vec<(usize, bool)>,
    }

    /// Writes `rows` as one batch either through `serialize_batch_command`
    /// alone or through the production try-then-fallback sequence in
    /// `execute_sp_execute_batch`.
    fn run_batch(
        packet_size: u32,
        collation: &SqlCollation,
        rows: &[Vec<RpcParameter>],
        fast_path: bool,
    ) -> BatchRun {
        let mut context = ExecutionContext::new();
        context.set_transaction_descriptor(1);
        let mut mock = MockNetworkWriter::new(packet_size);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let mut commands = Vec::with_capacity(rows.len());
        let result = block_on(async {
            for (index, row) in rows.iter().enumerate() {
                let first = index == 0;
                let rpc = SqlRpc::new_batch_command(
                    RpcType::ProcId(RpcProcs::Execute),
                    Some(row.clone()),
                    None,
                    collation,
                    &context,
                    first,
                );
                let position = usize::try_from(writer.position()).unwrap();
                let fast =
                    fast_path && rpc.try_write_batch_command_within_packet(&mut writer, first)?;
                commands.push((position, fast));
                if !fast {
                    rpc.serialize_batch_command(&mut writer, first).await?;
                }
            }
            writer.finalize().await
        });
        drop(writer);
        BatchRun {
            result: format!("{result:?}"),
            wire: mock.data,
            commands,
        }
    }

    /// Encoded command length measured on the async path alone, in a packet
    /// large enough that nothing flushes.
    fn command_len(row: &[RpcParameter], first: bool) -> usize {
        let collation = db_collation();
        let mut context = ExecutionContext::new();
        context.set_transaction_descriptor(1);
        let mut mock = MockNetworkWriter::new(32767);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let rpc = SqlRpc::new_batch_command(
            RpcType::ProcId(RpcProcs::Execute),
            Some(row.to_vec()),
            None,
            &collation,
            &context,
            first,
        );
        block_on(rpc.serialize_batch_command(&mut writer, first)).unwrap();
        let length = usize::try_from(writer.position()).unwrap();
        drop(writer);
        assert!(mock.data.is_empty());
        length
    }

    /// Non-zero so a swapped or misplaced collation field changes the wire.
    fn db_collation() -> SqlCollation {
        SqlCollation {
            info: 0x00D0_0409,
            lcid_language_id: 0x0409,
            col_flags: 0x0D,
            sort_id: 52,
        }
    }

    /// Differs from [`db_collation`]; NVARCHAR TYPE_INFO must never carry it.
    fn value_collation() -> SqlCollation {
        SqlCollation {
            info: 0x0010_0411,
            lcid_language_id: 0x0411,
            col_flags: 0x01,
            sort_id: 0,
        }
    }

    fn param(value: SqlType) -> RpcParameter {
        RpcParameter::new(None, StatusFlags::NONE, value)
    }

    fn utf16(text: &str) -> SqlString {
        SqlString::from_utf8_string(text.to_string())
    }

    fn shift_row(shift: usize) -> Vec<RpcParameter> {
        vec![
            param(SqlType::Int(Some(42))),
            param(SqlType::VarBinary(Some(vec![0xab; shift]), 8000)),
        ]
    }

    fn encrypted_param() -> RpcParameter {
        encrypted(SqlType::Int(Some(7)))
    }

    fn encrypted(value: SqlType) -> RpcParameter {
        use super::super::parameters::rpc_parameters::RpcEncryptionMetadata;
        let mut parameter = param(value);
        parameter.set_encrypted(
            Some(vec![1, 2, 3]),
            RpcEncryptionMetadata {
                cipher_algorithm_id: 2,
                encryption_type: 1,
                database_id: 5,
                cek_id: 6,
                cek_version: 1,
                cek_md_version: [9; 8],
                normalization_rule_version: 1,
            },
            false,
        );
        parameter
    }

    /// One command of the matrix and whether every parameter is fast-path
    /// eligible. The handle parameter leads, as in `execute_sp_execute_batch`.
    fn matrix_row(index: usize) -> (Vec<RpcParameter>, bool) {
        use crate::datatypes::sql_string::EncodingType;
        let by_ref = |value| RpcParameter::new(None, StatusFlags::BY_REF_VALUE, value);
        let text = "x".repeat(index % 9);
        let (parameters, eligible) = match index % 24 {
            0 => (
                vec![
                    param(SqlType::Int(Some(i32::MIN))),
                    param(SqlType::BigInt(Some(i64::MAX))),
                    param(SqlType::TinyInt(Some(u8::MAX))),
                    param(SqlType::NVarchar(Some(utf16(&text)), 20)),
                ],
                true,
            ),
            1 => (
                vec![
                    param(SqlType::Int(Some(i32::MAX))),
                    param(SqlType::BigInt(Some(i64::MIN))),
                    by_ref(SqlType::SmallInt(Some(i16::MIN))),
                    param(SqlType::NVarchar(None, 10)),
                ],
                true,
            ),
            2 => (
                vec![
                    param(SqlType::Int(None)),
                    param(SqlType::BigInt(None)),
                    param(SqlType::TinyInt(None)),
                    param(SqlType::SmallInt(None)),
                    param(SqlType::NVarchar(Some(utf16("")), 0)),
                    param(SqlType::NVarchar(None, 0)),
                ],
                true,
            ),
            3 => {
                let chars = 1 + index % 5;
                (
                    vec![by_ref(SqlType::NVarchar(
                        Some(utf16(&"y".repeat(chars))),
                        u16::try_from(chars).unwrap(),
                    ))],
                    true,
                )
            }
            4 => (
                vec![
                    param(SqlType::Int(Some(i32::try_from(index).unwrap()))),
                    param(SqlType::NVarchar(
                        Some(SqlString::new(
                            vec![0x41, 0, 0x42, 0],
                            EncodingType::LcidBased(value_collation()),
                        )),
                        2,
                    )),
                ],
                true,
            ),
            5 => (
                vec![param(SqlType::NVarchar(
                    Some(SqlString::new(vec![0x43, 0], EncodingType::DelayedSet)),
                    1,
                ))],
                true,
            ),
            6 => (
                vec![param(SqlType::NVarchar(Some(utf16("你好𐐀")), 4))],
                true,
            ),
            7 => (
                vec![param(SqlType::NVarchar(
                    Some(SqlString::new(
                        text.clone().into_bytes(),
                        EncodingType::Utf8,
                    )),
                    10,
                ))],
                false,
            ),
            8 => (
                vec![param(SqlType::NVarchar(Some(utf16(&text)), 4001))],
                false,
            ),
            9 => (
                vec![
                    param(SqlType::Int(Some(1))),
                    param(SqlType::Varchar(Some(utf16("abc")), 10)),
                ],
                false,
            ),
            10 if index % 120 == 10 => (vec![encrypted_param()], false),
            10 => (vec![param(SqlType::NVarcharMax(Some(utf16(&text))))], false),
            _ => (
                vec![
                    by_ref(SqlType::Int(Some(i32::try_from(index).unwrap()))),
                    param(SqlType::BigInt(Some(i64::try_from(index).unwrap() * 7))),
                    param(SqlType::NVarchar(Some(utf16(&"z".repeat(index % 13))), 30)),
                ],
                true,
            ),
        };
        let mut row = vec![param(SqlType::Int(Some(42)))];
        row.extend(parameters);
        (row, eligible)
    }

    #[test]
    fn batch_fast_path_matches_async_wire_across_packet_boundaries() {
        for packet_size in [512u32, 4096, 16192] {
            let max_payload = usize::try_from(packet_size).unwrap() - 8;
            let row_count = 2 * max_payload / 40;
            let (mut rows, mut eligible): (Vec<_>, Vec<_>) =
                (1..=row_count).map(matrix_row).unzip();
            // Full-width NVARCHAR(4000) commands: only a 16192-byte packet can
            // take them inline.
            for at in [row_count / 3, 2 * row_count / 3] {
                rows[at] = vec![
                    param(SqlType::Int(Some(42))),
                    param(SqlType::NVarchar(Some(utf16(&"w".repeat(4000))), 4000)),
                ];
                eligible[at] = true;
            }
            let lengths: Vec<_> = rows.iter().map(|row| command_len(row, false)).collect();
            let mut boundary_ends = std::collections::BTreeSet::new();
            let (mut fast_hits, mut commands) = (0usize, 0usize);
            for shift in 0..=100 {
                let mut batch = vec![shift_row(shift)];
                batch.extend(rows.iter().cloned());
                let slow = run_batch(packet_size, &db_collation(), &batch, false);
                let fast = run_batch(packet_size, &db_collation(), &batch, true);
                assert_eq!(slow.result, "Ok(())");
                assert_eq!(fast.result, slow.result);
                assert_eq!(fast.wire, slow.wire, "packet {packet_size}, shift {shift}");
                assert!(slow.commands.iter().all(|&(_, fast)| !fast));
                assert!(!fast.commands[0].1, "the first command owns ALL_HEADERS");
                for (index, &(position, took_fast_path)) in fast.commands.iter().enumerate().skip(1)
                {
                    assert_eq!(position, slow.commands[index].0);
                    let end = position + lengths[index - 1];
                    let row_eligible = eligible[index - 1];
                    assert_eq!(
                        took_fast_path,
                        row_eligible && end < max_payload,
                        "packet {packet_size}, shift {shift}, command {index} ends at {end}"
                    );
                    if row_eligible && (max_payload - 2..=max_payload + 1).contains(&end) {
                        boundary_ends.insert(end + 2 - max_payload);
                    }
                    fast_hits += usize::from(took_fast_path);
                    commands += 1;
                }
            }
            assert_eq!(
                boundary_ends.into_iter().collect::<Vec<_>>(),
                [0, 1, 2, 3],
                "commands must end at max-2, max-1 (fast) and max, max+1 (fallback)"
            );
            assert!(
                fast_hits * 10 > commands * 6,
                "packet {packet_size}: only {fast_hits} of {commands} commands took the fast path"
            );
        }
    }

    /// The last command ends at max-2 .. max+1, so `finalize` decides between
    /// one final packet and a header-only EOM after an exact fill.
    #[test]
    fn batch_fast_path_matches_trailing_eom_at_exact_fill() {
        let final_row = |chars: usize| {
            let mut row = vec![param(SqlType::Int(Some(42)))];
            for part in 0..3 {
                let part_chars = chars.saturating_sub(part * 4000).min(4000);
                row.push(param(SqlType::NVarchar(
                    Some(utf16(&"q".repeat(part_chars))),
                    4000,
                )));
            }
            row
        };
        for packet_size in [512u32, 4096, 16192] {
            let max_payload = usize::try_from(packet_size).unwrap() - 8;
            let base = command_len(&shift_row(0), true);
            let empty = command_len(&final_row(0), false);
            for offset in -2isize..=1 {
                let target = (max_payload as isize + offset) as usize - base - empty;
                let (chars, shift) = (target / 2, target % 2);
                let batch = vec![shift_row(shift), final_row(chars)];
                assert_eq!(command_len(&batch[1], false), empty + 2 * chars);
                let slow = run_batch(packet_size, &db_collation(), &batch, false);
                let fast = run_batch(packet_size, &db_collation(), &batch, true);
                assert_eq!(fast.commands[1].0, base + shift);
                assert_eq!(slow.result, "Ok(())");
                assert_eq!(fast.result, slow.result);
                assert_eq!(
                    fast.wire, slow.wire,
                    "packet {packet_size}, offset {offset}"
                );
                assert_eq!(
                    fast.commands[1].1,
                    offset < 0,
                    "packet {packet_size} {offset}"
                );
            }
        }
    }

    /// Values the async serializer rejects mid-parameter stay on that path,
    /// so the error and the bytes already sent are unchanged.
    #[test]
    fn batch_fast_path_leaves_mid_parameter_errors_to_the_async_path() {
        use crate::datatypes::sql_string::EncodingType;
        let odd = SqlType::NVarchar(
            Some(SqlString::new(
                vec![0x41, 0, 0x42],
                EncodingType::LcidBased(value_collation()),
            )),
            10,
        );
        let too_long = SqlType::NVarchar(Some(utf16("abcd")), 3);
        for packet_size in [512u32, 4096, 16192] {
            for invalid in [&odd, &too_long] {
                for at in [1, 7, 150, 400] {
                    let mut batch = vec![shift_row(at % 5)];
                    batch.extend((1..at).map(|index| matrix_row(index).0));
                    batch.push(vec![param(SqlType::Int(Some(42))), param(invalid.clone())]);
                    batch.push(matrix_row(at + 1).0);
                    let slow = run_batch(packet_size, &db_collation(), &batch, false);
                    let fast = run_batch(packet_size, &db_collation(), &batch, true);
                    assert!(
                        slow.result.starts_with("Err(UsageError("),
                        "{}",
                        slow.result
                    );
                    assert_eq!(fast.result, slow.result);
                    assert_eq!(fast.wire, slow.wire);
                    assert_eq!(fast.commands.len(), at + 1);
                    assert!(!fast.commands[at].1);
                }
            }
        }
    }

    /// TYPE_INFO for fixed-size types has one source shared by both paths, so
    /// equality tests cannot catch a wrong byte there; pin the bytes instead.
    #[test]
    fn fixed_type_info_bytes_are_pinned() {
        use crate::datatypes::column_values::{SqlDateTime2, SqlDateTimeOffset, SqlTime};
        let decimal = Some(DecimalParts::new(true, 5, 2, 1));
        type Case = (SqlType, Option<u8>, Option<u8>, &'static [u8]);
        let cases: Vec<Case> = vec![
            (SqlType::Bit(None), None, None, &[0x26, 1]),
            (SqlType::TinyInt(Some(1)), None, None, &[0x26, 1]),
            (SqlType::SmallInt(None), None, None, &[0x26, 2]),
            (SqlType::Int(None), None, None, &[0x26, 4]),
            (SqlType::BigInt(None), Some(9), Some(9), &[0x26, 8]),
            (SqlType::Real(None), None, None, &[0x6D, 4]),
            (SqlType::Float(None), None, None, &[0x6D, 8]),
            (SqlType::Decimal(decimal), None, None, &[0x6C, 17, 5, 2]),
            (
                SqlType::Decimal(decimal),
                Some(18),
                Some(4),
                &[0x6C, 17, 18, 4],
            ),
            (
                SqlType::Numeric(decimal),
                Some(18),
                None,
                &[0x6C, 17, 18, 2],
            ),
            (SqlType::Numeric(None), None, None, &[0x6C, 17, 1, 0]),
            (SqlType::Money(None), None, None, &[0x6E, 8]),
            (SqlType::SmallMoney(None), None, None, &[0x6E, 4]),
            (SqlType::DateTime(None), None, None, &[0x6F, 8]),
            (SqlType::SmallDateTime(None), None, None, &[0x6F, 4]),
            (SqlType::Uuid(None), None, None, &[0x24, 16]),
            (SqlType::Date(None), Some(9), Some(9), &[0x28]),
            (
                time_value::<SqlTime>(SqlType::Time, 3),
                None,
                None,
                &[0x29, 3],
            ),
            (
                time_value::<SqlTime>(SqlType::Time, 3),
                None,
                Some(5),
                &[0x29, 5],
            ),
            (SqlType::Time(None), None, None, &[0x29, 7]),
            (
                time_value::<SqlDateTime2>(SqlType::DateTime2, 0),
                Some(9),
                None,
                &[0x2A, 0],
            ),
            (SqlType::DateTime2(None), None, Some(2), &[0x2A, 2]),
            (
                time_value::<SqlDateTimeOffset>(SqlType::DateTimeOffset, 6),
                None,
                None,
                &[0x2B, 6],
            ),
            (SqlType::DateTimeOffset(None), None, None, &[0x2B, 7]),
        ];
        let collation = db_collation();
        for (value, precision, scale, expected) in cases {
            let mut mock = MockNetworkWriter::new(4096);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            block_on(value.write_type_info(&mut writer, &collation, precision, scale)).unwrap();
            assert_eq!(
                &writer.get_payload().into_inner()[8..],
                expected,
                "{value:?} {precision:?} {scale:?}"
            );
        }
    }

    #[test]
    fn batch_fast_path_eligibility_and_lengths() {
        use crate::datatypes::sql_string::EncodingType;
        let inline = |value| param(value).positional_inline_len();
        assert_eq!(inline(SqlType::TinyInt(Some(1))), Some(6));
        assert_eq!(inline(SqlType::TinyInt(None)), Some(5));
        assert_eq!(inline(SqlType::SmallInt(Some(1))), Some(7));
        assert_eq!(inline(SqlType::SmallInt(None)), Some(5));
        assert_eq!(inline(SqlType::Int(Some(1))), Some(9));
        assert_eq!(inline(SqlType::Int(None)), Some(5));
        assert_eq!(inline(SqlType::BigInt(Some(1))), Some(13));
        assert_eq!(inline(SqlType::BigInt(None)), Some(5));
        assert_eq!(inline(SqlType::Bit(Some(true))), Some(6));
        assert_eq!(inline(SqlType::Real(Some(1.0))), Some(9));
        assert_eq!(inline(SqlType::Float(None)), Some(5));
        assert_eq!(inline(SqlType::Decimal(None)), Some(7));
        assert_eq!(
            inline(SqlType::Numeric(Some(DecimalParts::new(true, 5, 2, 1)))),
            Some(24)
        );
        assert_eq!(inline(SqlType::Date(None)), Some(4));
        assert_eq!(inline(SqlType::Uuid(Some(uuid::Uuid::nil()))), Some(21));
        assert_eq!(inline(time_value(SqlType::Time, 7)), Some(10));
        assert_eq!(inline(time_value(SqlType::DateTimeOffset, 0)), Some(13));
        assert_eq!(inline(SqlType::VarBinary(Some(vec![1]), 10)), Some(8));
        assert_eq!(inline(SqlType::VarBinary(None, 8000)), Some(7));
        assert_eq!(inline(SqlType::NVarchar(None, 4000)), Some(12));
        assert_eq!(inline(SqlType::NVarchar(Some(utf16("ab")), 2)), Some(16));
        assert_eq!(
            inline(SqlType::NVarchar(Some(utf16(&"a".repeat(4000))), 4000)),
            Some(8012)
        );
        assert_eq!(inline(SqlType::Varchar(None, 10)), Some(12));
        for ineligible in [
            SqlType::NVarchar(None, 4001),
            SqlType::NVarchar(Some(utf16("abc")), 2),
            SqlType::NVarchar(Some(SqlString::new(b"ab".to_vec(), EncodingType::Utf8)), 10),
            SqlType::NVarchar(Some(SqlString::new(vec![1], EncodingType::DelayedSet)), 10),
            SqlType::NVarcharMax(None),
            SqlType::Varchar(None, 8001),
            SqlType::VarBinary(Some(vec![1; 11]), 10),
            SqlType::VarBinary(Some(vec![1]), 8001),
            SqlType::VarBinaryMax(Some(vec![1])),
            // Scale 8 is an async-path error.
            time_value(SqlType::Time, 8),
            time_value(SqlType::DateTime2, 8),
            time_value(SqlType::DateTimeOffset, 8),
        ] {
            assert_eq!(inline(ineligible.clone()), None, "{ineligible:?}");
        }
        assert_eq!(encrypted_param().positional_inline_len(), None);
        let streamed = RpcParameter::data_at_exec(
            None,
            StatusFlags::NONE,
            crate::message::parameters::rpc_parameters::StreamedSqlType::NVarcharMax,
        );
        assert_eq!(streamed.positional_inline_len(), None);
    }

    #[test]
    fn prepared_insert_batch_fast_path_matches_async_wire() {
        for packet_size in [512u32, 4096, 8000, 16192] {
            let rows: Vec<_> = (0..2000).map(insert_parameters).collect();
            let fast = run_batch(packet_size, &SqlCollation::default(), &rows, true);
            assert_eq!(fast.result, "Ok(())");
            assert_eq!(fast.wire, serialize_insert_batch(packet_size));
            let hits = fast.commands.iter().filter(|&&(_, fast)| fast).count();
            // Only commands at a packet boundary fall back (an exact fill can
            // push the next one back too); the first owns ALL_HEADERS.
            let packets = fast
                .wire
                .len()
                .div_ceil(usize::try_from(packet_size).unwrap());
            assert!(
                hits + 2 * packets + 1 >= 2000,
                "{packet_size}: {hits} fast commands"
            );

            // NVARCHAR(15) TYPE_INFO built by hand: the database collation,
            // info little-endian then sort_id.
            let collated = run_batch(packet_size, &db_collation(), &rows, true);
            let slow = run_batch(packet_size, &db_collation(), &rows, false);
            assert_eq!(collated.wire, slow.wire);
            let mut payload = Vec::new();
            for packet in collated.wire.chunks(usize::try_from(packet_size).unwrap()) {
                payload.extend_from_slice(&packet[8..]);
            }
            let type_info = [0xe7, 30, 0, 0x09, 0x04, 0xd0, 0x00, 52];
            assert_eq!(
                payload
                    .windows(type_info.len())
                    .filter(|window| *window == type_info)
                    .count(),
                2000
            );
        }
    }

    #[test]
    fn sp_execute_prefix_fast_path_matches_async_across_boundaries_and_rewind() {
        use crate::datatypes::sql_string::EncodingType;

        let utf8 = |s: &str| SqlString::new(s.as_bytes().to_vec(), EncodingType::Utf8);
        let collation = db_collation();
        let handle = param(SqlType::Int(Some(77)));
        let valid_row = || {
            vec![
                param(SqlType::SmallInt(Some(12))),
                param(SqlType::Varchar(Some(utf8("customer-000001")), 15)),
                param(SqlType::Varchar(Some(utf8("Seattle")), 9)),
                param(time_value(SqlType::DateTime2, 6)),
            ]
        };
        let ineligible_row = vec![
            param(SqlType::SmallInt(Some(12))),
            // Trailing non-ASCII UTF-8 forces rewind after leading handle + SmallInt wrote.
            param(SqlType::Varchar(Some(utf8("caf\u{e9}")), 10)),
        ];
        let invalid_row = vec![
            param(SqlType::SmallInt(Some(12))),
            param(SqlType::Varchar(Some(utf8("too-long-value")), 4)),
        ];

        let run_prefix_batch = |packet_size: u32, rows: &[Vec<RpcParameter>]| {
            let mut context = ExecutionContext::new();
            context.set_transaction_descriptor(1);
            let mut mock = MockNetworkWriter::new(packet_size);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            let mut fast_hits = 0usize;
            let result = block_on(async {
                for (index, row) in rows.iter().enumerate() {
                    let first = index == 0;
                    let wrote = SqlRpc::try_write_sp_execute_batch_within_packet(
                        &handle,
                        row,
                        &collation,
                        &mut writer,
                        first,
                    );
                    if first {
                        assert!(!wrote, "first command must not use inline fast path");
                    }
                    if index == 2 {
                        assert!(!wrote, "ineligible row must rewind and fall back");
                    }
                    if wrote {
                        fast_hits += 1;
                    } else {
                        let mut full = Vec::with_capacity(row.len() + 1);
                        full.push(handle.clone());
                        full.extend(row.iter().cloned());
                        let rpc = SqlRpc::new_batch_command(
                            RpcType::ProcId(RpcProcs::Execute),
                            Some(full),
                            None,
                            &collation,
                            &context,
                            first,
                        );
                        rpc.serialize_batch_command(&mut writer, first).await?;
                    }
                }
                writer.finalize().await
            });
            drop(writer);
            (result, mock.data, fast_hits)
        };

        for packet_size in [128u32, 256, 512, 4096] {
            // Enough valid rows to exceed `packet_size` and force at least one flush
            // even at 4096 bytes (`valid_row` encodes to ~82 bytes).
            let row_count = usize::try_from(packet_size).unwrap() / 40 + 4;
            let mut valid_rows = vec![valid_row(), valid_row(), ineligible_row.clone()];
            for _ in 0..row_count {
                valid_rows.push(valid_row());
            }

            let full_valid: Vec<Vec<RpcParameter>> = valid_rows
                .iter()
                .map(|r| {
                    let mut full = Vec::with_capacity(r.len() + 1);
                    full.push(handle.clone());
                    full.extend(r.iter().cloned());
                    full
                })
                .collect();

            // Pass 1: complete finalized batch — exercises `writer.finalize()` and EOM framing.
            let slow_ok = run_batch(packet_size, &collation, &full_valid, false);
            let (res_ok, wire_ok, hits_ok) = run_prefix_batch(packet_size, &valid_rows);
            assert!(res_ok.is_ok(), "packet_size={packet_size}: {res_ok:?}");
            assert!(
                hits_ok > 0,
                "packet_size={packet_size} must hit inline fast path"
            );
            assert!(
                !wire_ok.is_empty(),
                "packet_size={packet_size} must emit finalized wire bytes"
            );
            assert_eq!(format!("{res_ok:?}"), slow_ok.result);
            assert_eq!(wire_ok, slow_ok.wire);

            // Pass 2: post-flush validation failure on trailing invalid row.
            let mut failing_rows = valid_rows;
            failing_rows.push(invalid_row.clone());
            let mut full_failing = full_valid;
            let mut full_invalid = Vec::with_capacity(invalid_row.len() + 1);
            full_invalid.push(handle.clone());
            full_invalid.extend(invalid_row.iter().cloned());
            full_failing.push(full_invalid);

            let slow_err = run_batch(packet_size, &collation, &full_failing, false);
            let (res_err, wire_err, _) = run_prefix_batch(packet_size, &failing_rows);
            assert!(
                matches!(
                    res_err,
                    Err(Error::EncodedValueTooLong {
                        actual: 14,
                        maximum: 4
                    })
                ),
                "packet_size={packet_size}: {res_err:?}"
            );
            assert!(
                !wire_err.is_empty(),
                "packet_size={packet_size} must flush prior packets before trailing error"
            );
            assert_eq!(format!("{res_err:?}"), slow_err.result);
            assert_eq!(wire_err, slow_err.wire);
        }
    }

    #[test]
    fn every_rpc_inline_eligible_parameter_passes_preflight_validation() {
        use crate::datatypes::sql_string::EncodingType;

        let utf8 = |s: &str| SqlString::new(s.as_bytes().to_vec(), EncodingType::Utf8);
        let mut limited_str = utf8("abc");
        limited_str.set_narrow_string_byte_limit(2);
        let collation = db_collation();
        let eligible_candidates = vec![
            param(SqlType::Bit(Some(true))),
            param(SqlType::Bit(None)),
            param(SqlType::TinyInt(Some(7))),
            param(SqlType::SmallInt(Some(-3))),
            param(SqlType::Int(Some(42))),
            param(SqlType::BigInt(Some(99))),
            param(SqlType::Real(Some(1.5))),
            param(SqlType::Float(Some(2.5))),
            param(SqlType::Decimal(Some(DecimalParts::new(true, 10, 2, 123)))),
            param(SqlType::Numeric(None)),
            param(SqlType::Money(None)),
            param(SqlType::SmallMoney(None)),
            param(SqlType::Date(None)),
            param(SqlType::DateTime(None)),
            param(SqlType::SmallDateTime(None)),
            param(SqlType::Uuid(Some(uuid::Uuid::nil()))),
            param(time_value(SqlType::Time, 7)),
            param(time_value(SqlType::DateTime2, 6)),
            param(time_value(SqlType::DateTimeOffset, 3)),
            param(SqlType::VarBinary(Some(vec![1, 2, 3]), 10)),
            param(SqlType::VarBinary(None, 8000)),
            param(SqlType::NVarchar(Some(utf16("hello")), 10)),
            param(SqlType::NVarchar(None, 4000)),
            param(SqlType::Varchar(Some(utf8("ascii-123")), 9)),
            param(SqlType::Varchar(
                Some(SqlString::new(
                    vec![0xE9],
                    EncodingType::LcidBased(collation),
                )),
                1,
            )),
            param(SqlType::Varchar(None, 8000)),
        ];
        for candidate in &eligible_candidates {
            assert!(
                candidate.positional_inline_len().is_some(),
                "expected inline-eligible: {candidate:?}"
            );
            assert!(
                candidate.validate_before_send(&collation).is_ok(),
                "inline-eligible parameter failed preflight: {candidate:?}"
            );
        }

        // Over-length, byte-limited, and non-inline narrow string types must NOT
        // take the inline fast path.
        let ineligible_candidates = vec![
            param(SqlType::Varchar(Some(utf8("too-long")), 4)),
            param(SqlType::Varchar(Some(limited_str), 10)),
            param(SqlType::Varchar(Some(utf8("abc")), 10)).with_narrow_string_byte_limit(2),
            param(SqlType::Char(Some(utf8("ab")), 10)),
            param(SqlType::VarcharMax(Some(utf8("max")))),
            param(SqlType::Text(Some(utf8("text")))),
        ];
        for candidate in &ineligible_candidates {
            assert_eq!(
                candidate.positional_inline_len(),
                None,
                "must not be inline-eligible: {candidate:?}"
            );
        }
        assert!(
            ineligible_candidates[2]
                .validate_before_send(&collation)
                .is_err(),
            "over-limit parameter-level narrow_string_byte_limit must fail preflight"
        );
    }

    /// Fails or cancels the message at a chosen send.
    #[derive(Clone, Copy, Debug)]
    enum Fault {
        None,
        CancelledBeforeSend,
        CancelDuringSend(usize),
        FailSend(usize),
    }

    struct FaultyWriter {
        size: u32,
        data: Vec<u8>,
        sends: usize,
        fault: Fault,
        cancel: CancelHandle,
    }

    #[async_trait]
    impl crate::io::reader_writer::NetworkWriter for FaultyWriter {
        async fn send(&mut self, data: &[u8]) -> TdsResult<()> {
            self.sends += 1;
            match self.fault {
                Fault::FailSend(at) if at == self.sends => {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "injected",
                    )));
                }
                Fault::CancelDuringSend(at) if at == self.sends => self.cancel.cancel(),
                _ => {}
            }
            self.data.extend_from_slice(data);
            Ok(())
        }

        fn packet_size(&self) -> u32 {
            self.size
        }

        fn get_encryption_setting(&self) -> crate::core::NegotiatedEncryptionSetting {
            unimplemented!()
        }

        fn note_reset_dispatched(&mut self) {}

        fn take_reset_dispatched(&mut self) -> bool {
            false
        }
    }

    #[async_trait]
    impl crate::connection::transport::network_transport::TransportSslHandler for FaultyWriter {
        async fn enable_ssl(&mut self) -> TdsResult<()> {
            unimplemented!()
        }

        async fn disable_ssl(&mut self) -> TdsResult<()> {
            unimplemented!()
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum OrdinalMode {
        /// Every value through `write_rpc_value`, as before the fast path.
        Async,
        /// The production sequence, recording which values it wrote inline.
        Recorded,
        /// `serialize_prefix` itself.
        Production,
    }

    #[derive(Debug, PartialEq)]
    struct OrdinalRun {
        result: String,
        wire: Vec<u8>,
        send_attempted: bool,
        send_incomplete: bool,
        message_complete: bool,
    }

    /// Writes one `ValueBinding::ByOrdinal` RPC and finalizes it. Returns the
    /// run and, for [`OrdinalMode::Recorded`], each value's start position and
    /// whether it took the fast path.
    fn run_ordinal(
        packet_size: u32,
        positional: &[RpcParameter],
        values: &[RpcParameter],
        mode: OrdinalMode,
        fault: Fault,
    ) -> (OrdinalRun, Vec<(usize, bool)>) {
        let collation = db_collation();
        let mut context = ExecutionContext::new();
        context.set_transaction_descriptor(1);
        let root = CancelHandle::new();
        let request = root.child_handle();
        if matches!(fault, Fault::CancelledBeforeSend) {
            root.cancel();
        }
        let mut network = FaultyWriter {
            size: packet_size,
            data: Vec::new(),
            sends: 0,
            fault,
            cancel: root,
        };
        let rpc = SqlRpc::new(
            RpcType::ProcId(RpcProcs::Execute),
            Some(positional.to_vec()),
            Some(values.to_vec()),
            &collation,
            &context,
        )
        .with_value_binding(ValueBinding::ByOrdinal);
        let mut writer =
            PacketWriter::new(PacketType::RpcRequest, &mut network, None, Some(&request));
        let mut decisions = Vec::new();
        let result = block_on(async {
            if mode == OrdinalMode::Production {
                rpc.serialize_prefix(&mut writer).await?;
            } else {
                rpc.validate_parameters()?;
                write_headers(&rpc.headers, &mut writer).await?;
                rpc.write_proc(&mut writer).await?;
                rpc.write_positional_parameters(&mut writer).await?;
                let encoder = GenericEncoder::new();
                for value in rpc.named_parameters.iter().flatten() {
                    let position = usize::try_from(writer.position()).unwrap();
                    let fast = mode == OrdinalMode::Recorded
                        && value.try_write_positional_within_packet(&mut writer, &collation);
                    decisions.push((position, fast));
                    if !fast {
                        write_rpc_value(
                            value,
                            &mut writer,
                            &collation,
                            ValueBinding::ByOrdinal,
                            &encoder,
                        )
                        .await?;
                    }
                }
            }
            writer.finalize().await
        });
        let message = writer.suspend();
        let run = OrdinalRun {
            result: format!("{result:?}"),
            wire: network.data,
            send_attempted: message.send_attempted(),
            send_incomplete: message.send_incomplete(),
            message_complete: message.message_complete(),
        };
        (run, decisions)
    }

    /// Runs all three modes, asserts they agree, and returns the recorded run.
    fn run_ordinal_all_modes(
        packet_size: u32,
        positional: &[RpcParameter],
        values: &[RpcParameter],
        fault: Fault,
    ) -> (OrdinalRun, Vec<(usize, bool)>) {
        let (slow, slow_decisions) =
            run_ordinal(packet_size, positional, values, OrdinalMode::Async, fault);
        let (fast, decisions) = run_ordinal(
            packet_size,
            positional,
            values,
            OrdinalMode::Recorded,
            fault,
        );
        let (production, _) = run_ordinal(
            packet_size,
            positional,
            values,
            OrdinalMode::Production,
            fault,
        );
        assert_eq!(fast, slow, "packet {packet_size}, {fault:?}");
        assert_eq!(production, slow, "packet {packet_size}, {fault:?}");
        assert!(slow_decisions.iter().all(|&(_, fast)| !fast));
        for (index, &(position, _)) in decisions.iter().enumerate() {
            assert_eq!(position, slow_decisions[index].0);
        }
        (fast, decisions)
    }

    fn named(index: usize, flags: StatusFlags, value: SqlType) -> RpcParameter {
        RpcParameter::new(Some(format!("@P{index}")), flags, value)
    }

    fn tvp(cell: SqlType, column: SqlType) -> SqlType {
        use crate::datatypes::sql_tvp::{TvpColumnDef, TvpTableData, TvpTypeName};
        SqlType::Table(
            TvpTypeName::new(Some("dbo".to_string()), "T".to_string()),
            Some(TvpTableData::new(
                vec![TvpColumnDef::new(column)],
                vec![vec![cell]],
            )),
        )
    }

    /// A random ordinal value: mostly fast-path eligible integers and
    /// NVARCHAR, with PLP, TVP, encrypted and other async-only values.
    fn ordinal_value(
        rng: &mut crate::io::packet_writer::tests::SplitMix64,
        index: usize,
    ) -> RpcParameter {
        use crate::datatypes::sql_string::EncodingType;
        let flags = if rng.below(4) == 0 {
            StatusFlags::BY_REF_VALUE
        } else {
            StatusFlags::NONE
        };
        let bits = rng.next();
        let value = match rng.below(24) {
            0 | 1 => SqlType::TinyInt(Some(bits as u8)),
            2 => SqlType::TinyInt(None),
            3 | 4 => SqlType::SmallInt(Some(bits as i16)),
            5 => SqlType::SmallInt(None),
            6 | 7 => SqlType::Int(Some(bits as i32)),
            8 => SqlType::Int(None),
            9 => SqlType::BigInt(Some(bits as i64)),
            10 => SqlType::BigInt(None),
            11 => SqlType::NVarchar(Some(utf16(&"n".repeat(rng.below(12)))), 20),
            12 => SqlType::VarBinary(Some(vec![bits as u8; rng.below(21)]), 20),
            13 if bits & 1 == 0 => SqlType::NVarchar(None, 10),
            13 => SqlType::VarBinary(None, 8000),
            14 if bits & 1 == 0 => SqlType::NVarcharMax(Some(utf16("plp"))),
            14 => SqlType::VarBinary(Some(vec![7; 3]), 8001),
            15 => SqlType::Varchar(Some(utf16("abc")), 10),
            16 => SqlType::NVarchar(Some(SqlString::new(b"ab".to_vec(), EncodingType::Utf8)), 10),
            17..=20 => {
                // Every fixed-size type and time scale, including the
                // invalid scale the async path rejects.
                let values = fixed_values(bits);
                let value = values[rng.below(values.len())].clone();
                if matches!(
                    value,
                    SqlType::Time(Some(ref time)) if time.scale > 7
                ) || matches!(
                    value,
                    SqlType::DateTime2(Some(ref value)) if value.time.scale > 7
                ) || matches!(
                    value,
                    SqlType::DateTimeOffset(Some(ref value)) if value.datetime2.time.scale > 7
                ) {
                    SqlType::Float(Some(1.5))
                } else {
                    value
                }
            }
            21 => {
                let mut parameter = encrypted_param();
                parameter.name = Some(format!("@P{index}"));
                return parameter;
            }
            22 => {
                return with_metadata(
                    named(index, flags, SqlType::Decimal(None)),
                    (bits % 38) as u8 + 1,
                    0,
                );
            }
            _ => {
                return named(
                    index,
                    StatusFlags::NONE,
                    tvp(SqlType::Int(Some(7)), SqlType::Int(None)),
                );
            }
        };
        named(index, flags, value)
    }

    fn ordinal_values(seed: u64, count: usize) -> Vec<RpcParameter> {
        let mut rng = crate::io::packet_writer::tests::SplitMix64(seed);
        (1..=count)
            .map(|index| ordinal_value(&mut rng, index))
            .collect()
    }

    /// A TIME, DATETIME2 or DATETIMEOFFSET at `scale`.
    fn time_value<T: TimeLike>(wrap: fn(Option<T>) -> SqlType, scale: u8) -> SqlType {
        wrap(Some(T::at(crate::datatypes::column_values::SqlTime {
            time_nanoseconds: 863_999_999_999 - u64::from(scale) * 7_654_321,
            scale,
        })))
    }

    trait TimeLike {
        fn at(time: crate::datatypes::column_values::SqlTime) -> Self;
    }

    impl TimeLike for crate::datatypes::column_values::SqlTime {
        fn at(time: Self) -> Self {
            time
        }
    }

    impl TimeLike for crate::datatypes::column_values::SqlDateTime2 {
        fn at(time: crate::datatypes::column_values::SqlTime) -> Self {
            Self {
                days: 3_652_058,
                time,
            }
        }
    }

    impl TimeLike for crate::datatypes::column_values::SqlDateTimeOffset {
        fn at(time: crate::datatypes::column_values::SqlTime) -> Self {
            Self {
                datetime2: crate::datatypes::column_values::SqlDateTime2::at(time),
                offset: -840,
            }
        }
    }

    /// Every fixed-size type, non-NULL and NULL, with extreme values, every
    /// time scale and the edge scales the async path rejects.
    fn fixed_values(bits: u64) -> Vec<SqlType> {
        use crate::datatypes::column_values::{
            SqlDate, SqlDateTime, SqlDateTime2, SqlDateTimeOffset, SqlMoney, SqlSmallDateTime,
            SqlSmallMoney, SqlTime,
        };
        let mut values = vec![
            SqlType::Bit(Some(bits & 1 == 1)),
            SqlType::Bit(None),
            SqlType::TinyInt(Some(bits as u8)),
            SqlType::SmallInt(Some(bits as i16)),
            SqlType::Int(Some(bits as i32)),
            SqlType::BigInt(Some(bits as i64)),
            SqlType::Real(Some(f32::from_bits(bits as u32))),
            SqlType::Real(Some(f32::NAN)),
            SqlType::Real(None),
            SqlType::Float(Some(f64::from_bits(bits))),
            SqlType::Float(Some(f64::NEG_INFINITY)),
            SqlType::Float(None),
            SqlType::Decimal(Some(DecimalParts::new(
                false,
                38,
                10,
                u128::from(bits) << 61,
            ))),
            SqlType::Numeric(Some(DecimalParts::new(
                true,
                5,
                0,
                u128::from(bits % 99_999),
            ))),
            SqlType::Decimal(None),
            SqlType::Numeric(None),
            SqlType::Money(Some(SqlMoney {
                lsb_part: bits as i32,
                msb_part: (bits >> 32) as i32,
            })),
            SqlType::Money(None),
            SqlType::SmallMoney(Some(SqlSmallMoney {
                int_val: bits as i32,
            })),
            SqlType::SmallMoney(None),
            SqlType::Date(Some(SqlDate::unchecked_create(bits as u32 % 3_652_059))),
            SqlType::Date(None),
            SqlType::DateTime(Some(SqlDateTime {
                days: bits as i32 % 2_958_464,
                time: (bits >> 32) as u32 % 25_920_000,
            })),
            SqlType::DateTime(None),
            SqlType::SmallDateTime(Some(SqlSmallDateTime {
                days: bits as u16,
                time: (bits >> 16) as u16 % 1440,
            })),
            SqlType::SmallDateTime(None),
            SqlType::Uuid(Some(uuid::Uuid::from_u128(u128::from(bits) * 0x9E37_79B9))),
            SqlType::Uuid(None),
            SqlType::Time(None),
            SqlType::DateTime2(None),
            SqlType::DateTimeOffset(None),
        ];
        for scale in 0..=8 {
            values.push(time_value::<SqlTime>(SqlType::Time, scale));
            values.push(time_value::<SqlDateTime2>(SqlType::DateTime2, scale));
            values.push(time_value::<SqlDateTimeOffset>(
                SqlType::DateTimeOffset,
                scale,
            ));
        }
        values
    }

    /// TYPE_INFO overrides the parameter's metadata supplies, as for a typed
    /// NULL decimal or time.
    fn with_metadata(parameter: RpcParameter, precision: u8, scale: u8) -> RpcParameter {
        use crate::message::parameters::rpc_parameters::RpcTypeMetadata;
        parameter.with_type_metadata(RpcTypeMetadata {
            precision: Some(precision),
            scale: Some(scale),
        })
    }

    /// Each fixed-size value, alone in a packet large enough not to flush,
    /// encodes the same through `rpc_inline` as through the async serializer,
    /// with and without metadata overrides.
    #[test]
    fn fixed_inline_values_match_the_async_serializer() {
        let mut rng = crate::io::packet_writer::tests::SplitMix64(0x6669_7865_6432);
        let mut inline_count = 0;
        for _ in 0..64 {
            for value in fixed_values(rng.next()) {
                for parameter in [
                    param(value.clone()),
                    with_metadata(param(value.clone()), 18, 4),
                    with_metadata(
                        RpcParameter::new(None, StatusFlags::BY_REF_VALUE, value.clone()),
                        38,
                        7,
                    ),
                ] {
                    let (fast, async_ok) = inline_matches_async(&parameter);
                    assert_eq!(fast, async_ok, "{parameter:?}");
                    inline_count += usize::from(fast);
                }
            }
        }
        assert!(inline_count > 64 * 30 * 3, "{inline_count}");
    }

    /// Writes `parameter` alone, in a packet large enough not to flush,
    /// through the async serializer and through the sync path. The sync path
    /// may take only values the async one encodes without error, and must
    /// emit the same bytes. Returns whether it took the value and whether the
    /// async path succeeded.
    fn inline_matches_async(parameter: &RpcParameter) -> (bool, bool) {
        inline_matches_async_under(parameter, &db_collation())
    }

    fn inline_matches_async_under(
        parameter: &RpcParameter,
        collation: &SqlCollation,
    ) -> (bool, bool) {
        let collation = *collation;
        let mut mock = MockNetworkWriter::new(32767);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let result = block_on(write_rpc_value(
            parameter,
            &mut writer,
            &collation,
            ValueBinding::ByOrdinal,
            &GenericEncoder::new(),
        ));
        let slow = writer.get_payload().into_inner().split_off(8);
        drop(writer);
        let mut mock = MockNetworkWriter::new(32767);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let fast = parameter.try_write_positional_within_packet(&mut writer, &collation);
        let mut inline = writer.get_payload().into_inner();
        let inline = inline.split_off(inline.len().min(8));
        assert!(!fast || result.is_ok(), "{parameter:?}: {result:?}");
        if fast {
            assert_eq!(inline, slow, "{parameter:?}");
            assert_eq!(Some(inline.len()), parameter.positional_inline_len());
        } else {
            assert!(inline.is_empty());
        }
        (fast, result.is_ok())
    }

    /// VARBINARY(n) at every declared-length class, every data length around
    /// n, NULL, and the over-length and PLP values the sync path declines.
    #[test]
    fn varbinary_inline_values_match_the_async_serializer() {
        let mut inline = 0;
        let mut declined = 0;
        for max_len in [0u16, 1, 2, 255, 256, 7999, 8000, 8001, u16::MAX] {
            let lengths = [
                0,
                1,
                2,
                usize::from(max_len).saturating_sub(1),
                usize::from(max_len),
                usize::from(max_len) + 1,
            ];
            let mut values: Vec<SqlType> = lengths
                .iter()
                .map(|&len| {
                    SqlType::VarBinary(Some((0..len).map(|i| (i * 7) as u8).collect()), max_len)
                })
                .collect();
            values.push(SqlType::VarBinary(None, max_len));
            for value in values {
                for parameter in [
                    param(value.clone()),
                    RpcParameter::new(None, StatusFlags::BY_REF_VALUE, value.clone()),
                ] {
                    let (fast, async_ok) = inline_matches_async(&parameter);
                    let over_length = matches!(
                        &value,
                        SqlType::VarBinary(Some(bytes), _) if bytes.len() > usize::from(max_len)
                    );
                    // Over-length data is an async error only below PLP.
                    assert_eq!(async_ok, !(over_length && max_len <= 8000), "{value:?}");
                    assert_eq!(fast, max_len <= 8000 && !over_length, "{value:?}");
                    if fast {
                        inline += 1;
                    } else {
                        declined += 1;
                    }
                }
            }
        }
        assert!(inline > 0 && declined > 0);
        assert_eq!(
            inline_matches_async(&param(SqlType::VarBinaryMax(Some(vec![1])))),
            (false, true)
        );
    }

    /// SQL_Latin1_General_CP1_CI_AS (cp1252), Japanese_CI_AS (CP932) and
    /// Latin1_General_100_CI_AS_SC_UTF8.
    fn narrow_collations() -> [SqlCollation; 3] {
        [
            db_collation(),
            SqlCollation {
                info: 0x00D0_0411,
                lcid_language_id: 0x0411,
                col_flags: 0x0D,
                sort_id: 0,
            },
            SqlCollation {
                info: 0x04D0_0409,
                lcid_language_id: 0x0409,
                col_flags: 0x4D,
                sort_id: 0,
            },
        ]
    }

    fn utf8_varchar(text: &str, max_len: u16) -> SqlType {
        use crate::datatypes::sql_string::EncodingType;
        SqlType::Varchar(
            Some(SqlString::new(text.as_bytes().to_vec(), EncodingType::Utf8)),
            max_len,
        )
    }

    /// VARCHAR(n) around n and the PLP boundary, from every source encoding,
    /// under each narrow collation. Only non-NULL values whose wire bytes are
    /// their source bytes and fit n are written inline; trailing-blank
    /// fitting, 22001 and every transcode stay on the async path.
    #[test]
    fn varchar_inline_values_match_the_async_serializer() {
        use crate::datatypes::sql_string::EncodingType;
        use crate::message::parameters::rpc_parameters::StreamedSqlType;
        let (mut inline, mut declined) = (0, 0);
        for collation in narrow_collations() {
            for max_len in [0u16, 1, 2, 255, 7999, 8000, 8001, u16::MAX] {
                let n = usize::from(max_len);
                let plp = max_len > 8000;
                // (value, source bytes are wire bytes, length, excess is all blanks)
                let mut cases: Vec<(SqlType, bool, usize, bool)> = Vec::new();
                for (text, blanks) in [
                    (String::new(), true),
                    ("a".repeat(n.saturating_sub(1)), true),
                    ("a".repeat(n), true),
                    (format!("{} ", "a".repeat(n)), true),
                    (format!("{}   ", "b".repeat(n)), true),
                    (format!("{}c", "c".repeat(n)), false),
                ] {
                    let len = text.len();
                    cases.push((utf8_varchar(&text, max_len), true, len, blanks));
                }
                // CP932 lead/trail bytes and cp1252 bytes the server sees as-is.
                for raw in [[0x82, 0xa0].repeat(n / 2), vec![0xe9; n + 1]] {
                    let len = raw.len();
                    for encoding in [
                        EncodingType::LcidBased(collation),
                        EncodingType::LcidBased(value_collation()),
                        EncodingType::DelayedSet,
                    ] {
                        let value =
                            SqlType::Varchar(Some(SqlString::new(raw.clone(), encoding)), max_len);
                        cases.push((value, true, len, false));
                    }
                }
                for text in ["é", "日本", "a\u{1F600}"] {
                    cases.push((utf8_varchar(text, max_len), false, 0, false));
                }
                cases.push((
                    SqlType::Varchar(Some(utf16("abc")), max_len),
                    false,
                    0,
                    false,
                ));
                cases.push((SqlType::Varchar(None, max_len), true, 0, true));

                for (value, transparent, len, blanks) in cases {
                    let over = !plp && len > n;
                    let expected = transparent && !plp && !over;
                    for parameter in [
                        param(value.clone()),
                        RpcParameter::new(None, StatusFlags::BY_REF_VALUE, value.clone()),
                    ] {
                        let (fast, async_ok) = inline_matches_async_under(&parameter, &collation);
                        assert_eq!(fast, expected, "{collation:?} {value:?}");
                        if transparent {
                            assert_eq!(async_ok, !over || blanks, "{collation:?} {value:?}");
                        }
                        if fast {
                            inline += 1;
                        } else {
                            declined += 1;
                        }
                    }
                    if !expected {
                        continue;
                    }
                    let mut excluded = vec![
                        param(value.clone()).with_narrow_string_byte_limit(n + 8),
                        encrypted(value.clone()),
                    ];
                    if let SqlType::Varchar(Some(string), _) = &value {
                        let mut string = string.clone();
                        string.set_narrow_string_byte_limit(n + 8);
                        excluded.push(param(SqlType::Varchar(Some(string), max_len)));
                    }
                    for parameter in excluded {
                        assert_eq!(parameter.positional_inline_len(), None, "{value:?}");
                        let (fast, async_ok) = inline_matches_async_under(&parameter, &collation);
                        assert!(!fast && async_ok, "{value:?}");
                    }
                }
            }
        }
        assert!(inline > 100 && declined > 100, "{inline} {declined}");
        let streamed =
            RpcParameter::data_at_exec(None, StatusFlags::NONE, StreamedSqlType::VarcharMax);
        assert_eq!(streamed.positional_inline_len(), None);
        assert_eq!(
            param(utf8_varchar("ab", 10)).positional_inline_len(),
            Some(2 + 8 + 2 + 2)
        );
    }

    /// Every ASCII byte is its own wire byte under every collation the
    /// serializer resolves, including OEM sort IDs and the Latin-1 fallback.
    #[test]
    fn ascii_varchar_inline_matches_the_async_serializer_under_every_collation() {
        let ascii: String = (0u8..0x80).map(char::from).collect();
        let lcids = [
            0x0409u32,
            0x0411,
            0x0804,
            0x0412,
            0x0404,
            0x041E,
            0x0405,
            0x0419,
            0x0408,
            0x041F,
            0x040D,
            0x0401,
            0x0425,
            0x042A,
            0x0001_0000,
            0x0007_FFFF,
        ];
        let mut collations: Vec<SqlCollation> = (0..=u8::MAX)
            .map(|sort_id| SqlCollation {
                info: 0x00D0_0409,
                lcid_language_id: 0x0409,
                col_flags: 0x0D,
                sort_id,
            })
            .collect();
        for lcid in lcids {
            for col_flags in [0x0Du8, 0x4D] {
                collations.push(SqlCollation {
                    info: (u32::from(col_flags) << 20) | lcid,
                    lcid_language_id: i32::try_from(lcid).unwrap(),
                    col_flags,
                    sort_id: 0,
                });
            }
        }
        for collation in collations {
            for max_len in [128u16, 8000] {
                let parameter = param(utf8_varchar(&ascii, max_len));
                assert_eq!(
                    inline_matches_async_under(&parameter, &collation),
                    (true, true),
                    "{collation:?}"
                );
            }
        }
    }

    /// An insert row shaped like mssql-python's `executemany`: the handle,
    /// narrow text, a number, more text and a NULL. Some rows carry a
    /// non-ASCII value the fast path declines after writing the earlier ones,
    /// so the whole command rewinds.
    fn varchar_row(index: usize) -> (Vec<RpcParameter>, bool) {
        use crate::datatypes::sql_string::EncodingType;
        let mut row = vec![
            param(SqlType::Int(Some(42))),
            param(utf8_varchar(&format!("customer-{index:06}"), 50)),
            param(SqlType::SmallInt(Some(
                i16::try_from(index % 1000).unwrap(),
            ))),
            param(SqlType::Varchar(
                Some(SqlString::new(
                    [0x82, 0xa0].repeat(index % 7),
                    EncodingType::LcidBased(value_collation()),
                )),
                20,
            )),
            param(utf8_varchar(&"x".repeat(index % 23), 30)),
            param(SqlType::Varchar(None, [1, 255, 8000][index % 3])),
        ];
        let eligible = !index.is_multiple_of(17);
        if !eligible {
            row.push(param(utf8_varchar("é", 10)));
        }
        (row, eligible)
    }

    #[test]
    fn varchar_batch_matches_async_wire_across_packet_boundaries() {
        for packet_size in [512u32, 4096, 16192] {
            let max_payload = usize::try_from(packet_size).unwrap() - 8;
            let (rows, eligible): (Vec<_>, Vec<_>) =
                (1..=2 * max_payload / 50).map(varchar_row).unzip();
            let lengths: Vec<_> = rows.iter().map(|row| command_len(row, false)).collect();
            let mut boundary_ends = std::collections::BTreeSet::new();
            let (mut fast_hits, mut commands) = (0usize, 0usize);
            for collation in narrow_collations() {
                for shift in 0..=40 {
                    let mut batch = vec![shift_row(shift)];
                    batch.extend(rows.iter().cloned());
                    let slow = run_batch(packet_size, &collation, &batch, false);
                    let fast = run_batch(packet_size, &collation, &batch, true);
                    assert_eq!(slow.result, "Ok(())");
                    assert_eq!(fast.result, slow.result);
                    assert_eq!(fast.wire, slow.wire, "packet {packet_size}, shift {shift}");
                    for (index, &(position, took_fast_path)) in
                        fast.commands.iter().enumerate().skip(1)
                    {
                        assert_eq!(position, slow.commands[index].0);
                        let end = position + lengths[index - 1];
                        let row_eligible = eligible[index - 1];
                        assert_eq!(
                            took_fast_path,
                            row_eligible && end < max_payload,
                            "packet {packet_size}, shift {shift}, command {index} ends at {end}"
                        );
                        if row_eligible && (max_payload - 2..=max_payload + 1).contains(&end) {
                            boundary_ends.insert(end + 2 - max_payload);
                        }
                        fast_hits += usize::from(took_fast_path);
                        commands += 1;
                    }
                }
            }
            assert_eq!(
                boundary_ends.into_iter().collect::<Vec<_>>(),
                [0, 1, 2, 3],
                "commands must end at max-2, max-1 (fast) and max, max+1 (fallback)"
            );
            assert!(
                fast_hits * 10 > commands * 6,
                "packet {packet_size}: only {fast_hits} of {commands} commands took the fast path"
            );
        }
    }

    /// The last VARCHAR command ends at max-2 .. max+1, so `finalize` decides
    /// between one final packet and a header-only EOM after an exact fill.
    #[test]
    fn varchar_batch_matches_trailing_eom_at_exact_fill() {
        let final_row = |bytes: usize| {
            let mut row = vec![
                param(SqlType::Int(Some(42))),
                param(SqlType::Varchar(None, 8000)),
            ];
            for part in 0..3 {
                let part_bytes = bytes.saturating_sub(part * 8000).min(8000);
                row.push(param(utf8_varchar(&"q".repeat(part_bytes), 8000)));
            }
            row.push(param(SqlType::Varchar(None, 1)));
            row
        };
        for collation in narrow_collations() {
            for packet_size in [512u32, 4096, 16192] {
                let max_payload = usize::try_from(packet_size).unwrap() - 8;
                let base = command_len(&shift_row(0), true);
                let empty = command_len(&final_row(0), false);
                for offset in -2isize..=1 {
                    let bytes = (max_payload as isize + offset) as usize - base - empty;
                    let batch = vec![shift_row(0), final_row(bytes)];
                    assert_eq!(command_len(&batch[1], false), empty + bytes);
                    let slow = run_batch(packet_size, &collation, &batch, false);
                    let fast = run_batch(packet_size, &collation, &batch, true);
                    assert_eq!(fast.commands[1].0, base);
                    assert_eq!(slow.result, "Ok(())");
                    assert_eq!(fast.result, slow.result);
                    assert_eq!(
                        fast.wire, slow.wire,
                        "packet {packet_size}, offset {offset}"
                    );
                    assert_eq!(
                        fast.commands[1].1,
                        offset < 0,
                        "packet {packet_size} {offset}"
                    );
                }
            }
        }
    }

    /// The `sp_execute` handle, then a pad that shifts every value by one byte
    /// per step.
    fn ordinal_prefix(shift: usize) -> Vec<RpcParameter> {
        vec![
            param(SqlType::Int(Some(1))),
            param(SqlType::VarBinary(Some(vec![0xab; shift]), 8000)),
        ]
    }

    #[test]
    fn ordinal_values_match_async_wire_across_packet_boundaries() {
        for packet_size in [512u32, 4096, 16192] {
            let max_payload = usize::try_from(packet_size).unwrap() - 8;
            let values = ordinal_values(u64::from(packet_size), 2 * max_payload / 9);
            let mut boundary_ends = std::collections::BTreeSet::new();
            let (mut fast_hits, mut eligible_values) = (0usize, 0usize);
            for shift in 0..=100 {
                let (run, decisions) = run_ordinal_all_modes(
                    packet_size,
                    &ordinal_prefix(shift),
                    &values,
                    Fault::None,
                );
                assert_eq!(run.result, "Ok(())");
                assert!(run.message_complete);
                for (value, &(position, fast)) in values.iter().zip(&decisions) {
                    let Some(length) = value.positional_inline_len() else {
                        assert!(!fast);
                        continue;
                    };
                    let end = position + length;
                    assert_eq!(
                        fast,
                        end < max_payload,
                        "packet {packet_size}, shift {shift}"
                    );
                    if (max_payload - 2..=max_payload + 1).contains(&end) {
                        boundary_ends.insert(end + 2 - max_payload);
                    }
                    fast_hits += usize::from(fast);
                    eligible_values += 1;
                }
            }
            assert_eq!(
                boundary_ends.into_iter().collect::<Vec<_>>(),
                [0, 1, 2, 3],
                "values must end at max-2, max-1 (fast) and max, max+1 (fallback)"
            );
            assert!(
                fast_hits * 10 > eligible_values * 9,
                "packet {packet_size}: {fast_hits} of {eligible_values} eligible values inline"
            );
        }
    }

    /// The last value ends at max-2 .. max+1, so `finalize` decides between
    /// one final packet and a header-only EOM after an exact fill.
    #[test]
    fn ordinal_values_match_trailing_eom_at_exact_fill() {
        let pads = |bytes: usize| {
            let mut prefix = vec![param(SqlType::Int(Some(1)))];
            for part in 0..3 {
                let part_bytes = bytes.saturating_sub(part * 8000).min(8000);
                prefix.push(param(SqlType::VarBinary(
                    Some(vec![0xab; part_bytes]),
                    8000,
                )));
            }
            prefix
        };
        let lasts = [
            (StatusFlags::NONE, SqlType::TinyInt(Some(9))),
            (StatusFlags::BY_REF_VALUE, SqlType::TinyInt(None)),
            (StatusFlags::NONE, SqlType::SmallInt(Some(-9))),
            (StatusFlags::NONE, SqlType::SmallInt(None)),
            (StatusFlags::BY_REF_VALUE, SqlType::Int(Some(9))),
            (StatusFlags::NONE, SqlType::BigInt(Some(-9))),
            (StatusFlags::NONE, SqlType::NVarchar(Some(utf16("abc")), 3)),
            (StatusFlags::NONE, SqlType::NVarchar(None, 3)),
            (StatusFlags::NONE, SqlType::Bit(Some(true))),
            (StatusFlags::BY_REF_VALUE, SqlType::Real(Some(-0.5))),
            (StatusFlags::NONE, SqlType::Float(None)),
            (
                StatusFlags::NONE,
                SqlType::Decimal(Some(DecimalParts::new(false, 20, 4, 12_345))),
            ),
            (StatusFlags::NONE, SqlType::Uuid(Some(uuid::Uuid::max()))),
            (StatusFlags::NONE, time_value(SqlType::DateTimeOffset, 7)),
            (StatusFlags::BY_REF_VALUE, time_value(SqlType::Time, 2)),
            (
                StatusFlags::NONE,
                SqlType::VarBinary(Some(vec![0xcd; 3]), 3),
            ),
            (StatusFlags::BY_REF_VALUE, SqlType::VarBinary(None, 8000)),
        ];
        for (flags, last) in lasts {
            let values = vec![
                named(1, StatusFlags::NONE, SqlType::SmallInt(Some(1))),
                named(2, flags, last.clone()),
            ];
            let (unsplit, _) =
                run_ordinal(32767, &pads(0), &values, OrdinalMode::Async, Fault::None);
            let base = unsplit.wire.len() - 8;
            for packet_size in [512u32, 4096, 16192] {
                let max_payload = usize::try_from(packet_size).unwrap() - 8;
                for offset in -2isize..=1 {
                    let end = max_payload.checked_add_signed(offset).unwrap();
                    let (run, decisions) =
                        run_ordinal_all_modes(packet_size, &pads(end - base), &values, Fault::None);
                    assert_eq!(run.result, "Ok(())");
                    let (position, fast) = decisions[1];
                    assert_eq!(position + values[1].positional_inline_len().unwrap(), end);
                    assert_eq!(fast, offset < 0, "{last:?}, packet {packet_size}, {offset}");
                    if offset == 0 {
                        // Unchecked async writes fill the packet without
                        // flushing; checked ones flush and owe a bare EOM.
                        let packet = usize::try_from(packet_size).unwrap();
                        assert!([packet, packet + 8].contains(&run.wire.len()));
                    }
                }
            }
        }
    }

    /// A cancel or network failure at a flush the async fallback reaches
    /// leaves the same bytes, error and message state as the async path.
    #[test]
    fn ordinal_values_match_async_path_on_send_failure() {
        let values = ordinal_values(0x66_6175_6c74, 400);
        for fault in [
            Fault::CancelledBeforeSend,
            Fault::FailSend(1),
            Fault::FailSend(2),
            Fault::CancelDuringSend(1),
            Fault::CancelDuringSend(3),
        ] {
            for shift in 0..=40 {
                let (run, _) = run_ordinal_all_modes(512, &ordinal_prefix(shift), &values, fault);
                assert!(run.result.starts_with("Err("), "{fault:?}: {}", run.result);
                assert!(!run.message_complete);
            }
        }
    }

    /// A TVP that fails after earlier ordinal values have flushed.
    #[test]
    fn ordinal_values_match_async_path_on_tvp_error_after_flush() {
        let invalid = tvp(
            SqlType::Varchar(Some(utf16("too long")), 2),
            SqlType::Varchar(None, 2),
        );
        for packet_size in [512u32, 4096] {
            let mut values = ordinal_values(7, 2 * usize::try_from(packet_size).unwrap() / 9);
            values.push(named(values.len() + 1, StatusFlags::NONE, invalid.clone()));
            values.push(named(
                values.len() + 1,
                StatusFlags::NONE,
                SqlType::Int(Some(1)),
            ));
            for shift in 0..=8 {
                let (run, _) = run_ordinal_all_modes(
                    packet_size,
                    &ordinal_prefix(shift),
                    &values,
                    Fault::None,
                );
                assert!(run.result.starts_with("Err("), "{}", run.result);
                assert!(
                    run.send_attempted,
                    "packet {packet_size}: no flush before the TVP"
                );
                assert!(!run.message_complete);
            }
        }
    }
}

#[cfg(test)]
mod request_text_tests {
    use super::*;
    use crate::datatypes::{sql_string::SqlString, sqltypes::SqlType};
    use crate::io::packet_writer::tests::MockNetworkWriter;
    use crate::message::parameters::rpc_parameters::{RequestText, StatusFlags};
    use futures::executor::block_on;

    fn serialize(
        packet_size: u32,
        proc: RpcProcs,
        positional: Vec<RpcParameter>,
        named: Vec<RpcParameter>,
    ) -> Vec<u8> {
        let mut mock = MockNetworkWriter::new(packet_size);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation::default();
        let context = ExecutionContext::new();
        let rpc = SqlRpc::new(
            RpcType::ProcId(proc),
            Some(positional),
            Some(named),
            &collation,
            &context,
        )
        .with_value_binding(ValueBinding::ByOrdinal);
        block_on(rpc.serialize(&mut writer)).unwrap();
        drop(writer);
        mock.data
    }

    fn materialized(text: &str) -> RpcParameter {
        RpcParameter::new(
            None,
            StatusFlags::NONE,
            SqlType::NVarcharMax(Some(SqlString::from_utf8_string(text.to_string()))),
        )
    }

    fn streamed(text: &str) -> RpcParameter {
        RpcParameter::request_text(RequestText::new(text.to_string()).unwrap())
    }

    /// A positional `varbinary` of `padding` bytes, then `text` as the last
    /// parameter, so moving `padding` by one moves the text's end by one byte.
    fn padded_text_rpc(
        packet_size: u32,
        padding: usize,
        text: &str,
        build: fn(&str) -> RpcParameter,
    ) -> Vec<u8> {
        let pad = RpcParameter::new(
            None,
            StatusFlags::NONE,
            SqlType::VarBinary(Some(vec![0xab; padding]), 8000),
        );
        serialize(
            packet_size,
            RpcProcs::ExecuteSql,
            vec![pad, build(text)],
            Vec::new(),
        )
    }

    /// Sweeping the padding across a whole packet puts the end of the text at
    /// every offset of a packet, including exactly on its end, so the PLP
    /// terminator opens the final packet on its own.
    #[test]
    fn request_text_matches_materialized_at_every_packet_offset() {
        let text = format!("{}é", "a😀".repeat(40));
        let last_unit = 0xE9u16.to_le_bytes();
        for packet_size in [512u32, 513] {
            let packet = usize::try_from(packet_size).unwrap();
            let mut terminator_alone = false;
            for padding in 0..packet {
                let wire = padded_text_rpc(packet_size, padding, &text, streamed);
                assert_eq!(
                    wire,
                    padded_text_rpc(packet_size, padding, &text, materialized),
                    "packet {packet_size} padding {padding}"
                );
                let last_packet_start = wire.len() - (wire.len() - 1) % packet - 1;
                if wire.len() - last_packet_start == 8 + 4 {
                    assert_eq!(wire[last_packet_start + 8..], [0; 4]);
                    assert_eq!(wire[last_packet_start - 2..last_packet_start], last_unit);
                    terminator_alone = true;
                }
            }
            assert!(terminator_alone, "packet {packet_size}");
        }
    }

    /// Random text of every UTF-8 width, at random sizes, offsets and packet
    /// sizes, frames identically to the materialized UTF-16 value.
    #[test]
    fn request_text_matches_materialized_for_random_text() {
        use crate::io::packet_writer::tests::SplitMix64;

        const ALPHABET: &[&str] = &["a", "\u{7f}", "\u{80}", "é", "東", "😀", "\u{10ffff}", "\0"];
        let mut rng = SplitMix64(0x7265_7174_6578_7431);
        for _ in 0..300 {
            let packet_size = [512u32, 513, 4096][rng.below(3)];
            let packet = usize::try_from(packet_size).unwrap();
            let len = rng.below(3 * packet);
            let text: String = (0..len)
                .map(|_| match rng.below(3) {
                    0 => ALPHABET[rng.below(ALPHABET.len())],
                    _ => "x",
                })
                .collect();
            let padding = rng.below(packet);
            assert_eq!(
                padded_text_rpc(packet_size, padding, &text, streamed),
                padded_text_rpc(packet_size, padding, &text, materialized),
                "packet {packet_size} padding {padding} text {text:?}"
            );
        }
    }
}
