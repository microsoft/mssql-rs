// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::borrow::Cow;
use std::fmt::Write as _;

use bitflags::bitflags;

use crate::datatypes::column_values::DEFAULT_VARTIME_SCALE;
use crate::datatypes::encoder::GenericEncoder;
use crate::datatypes::sql_string::{EncodingType, SqlString};
use crate::datatypes::sql_tvp::{
    TvpColumnDef, TvpTypeName, validate_tvp_columns, write_tvp_column_metadata,
    write_tvp_order_unique, write_tvp_type_name,
};
use crate::datatypes::sql_udt::UdtTypeName;
use crate::datatypes::sqldatatypes::VectorBaseType;
use crate::datatypes::sqltypes::{RpcInlineValue, SqlType};
use crate::datatypes::tds_value_serializer::{PLP_TERMINATOR, PLP_UNKNOWN_LEN, TdsValueSerializer};
pub use crate::message::parameters::parameter_name::ParameterName;
use crate::{
    core::TdsResult,
    datatypes::sqldatatypes::TdsDataType,
    error::{Error, TvpParameterRef},
    io::packet_writer::{PacketWriter, TdsPacketWriter, TdsPacketWriterUnchecked},
    token::tokens::SqlCollation,
};

/// Maximum byte length sent inline (non-PLP) for a BIGVARBINARY value; longer
/// ciphertexts use PLP chunked encoding. Mirrors JDBC
/// `DataTypes.SHORT_VARTYPE_MAX_BYTES`.
const SHORT_VARTYPE_MAX_BYTES: usize = 8000;

/// PLP length sentinel written as the BIGVARBINARY max length for values that
/// exceed [`SHORT_VARTYPE_MAX_BYTES`]. Mirrors JDBC `DataTypes.SQL_USHORTVARMAXLEN`.
const SQL_USHORTVARMAXLEN: u16 = 0xFFFF;

/// Longest RPC parameter name, in UTF-16 units. SQL Server rejects longer
/// names with error 8005, and the B_VARCHAR counts 0xFE/0xFF would read as
/// NoExecFlag/BatchFlag ([MS-TDS] 2.2.6.6). See the "MS-TDS 2.2.6.6 — RPC
/// parameter name length" entry in docs/protocols/spec-ambiguities.md.
const MAX_PARAM_NAME_UTF16_UNITS: u8 = 128;

bitflags! {
    /// TDS RPC parameter status flags.
    ///
    /// Controls how the server interprets each parameter value. Use
    /// [`BY_REF_VALUE`](Self::BY_REF_VALUE) for output parameters.
    #[derive(Debug, Clone, Copy)]
    pub struct StatusFlags: u8 {
        /// No flags set.
        const NONE = 0b0000_0000;
        /// Parameter is passed by reference (output parameter).
        const BY_REF_VALUE = 0b0000_0001;
        /// Use the parameter's default value.
        const DEFAULT_VALUE = 0b0000_0010;
        /// Reserved by the TDS protocol.
        const RESERVED_BIT_1 = 0b0000_0100;
        /// Parameter value is encrypted.
        const ENCRYPTED = 0b0000_1000;
        /// Reserved by the TDS protocol.
        const RESERVED_BIT_4 = 0b0001_0000;
    }
}

/// Cipher metadata for an encrypted RPC parameter.
///
/// Written as the `CryptoMetaData` block following an encrypted parameter's
/// value in an RPC request (MS-TDS 2.2.6.6). These fields are populated from
/// the results of `sp_describe_parameter_encryption`. Mirrors JDBC
/// `writeCryptoMetaData`.
#[derive(Debug, Clone)]
pub(crate) struct RpcEncryptionMetadata {
    /// Cipher algorithm id (`0x02` = `AEAD_AES_256_CBC_HMAC_SHA256`, see
    /// `AEAD_AES_256_CBC_HMAC_SHA256_ALGORITHM_ID`).
    pub(crate) cipher_algorithm_id: u8,
    /// Encryption type (`1` = deterministic, `2` = randomized).
    pub(crate) encryption_type: u8,
    /// Database id of the column encryption key.
    pub(crate) database_id: i32,
    /// Column encryption key id.
    pub(crate) cek_id: i32,
    /// Column encryption key version.
    pub(crate) cek_version: i32,
    /// Column encryption key metadata version (8 bytes).
    pub(crate) cek_md_version: [u8; 8],
    /// Normalization rule version (currently `1`).
    pub(crate) normalization_rule_version: u8,
}

/// Precision and scale for a parameter whose value cannot carry them.
///
/// A `None`-valued `Decimal`/`Numeric` or `Time`/`DateTime2`/`DateTimeOffset`
/// has no value to read precision and scale from, so a typed NULL would
/// otherwise fall back to the TDS defaults. By default this metadata drives both
/// the SQL declaration and wire `TYPE_INFO`. A separate bound SQL numeric target
/// can be specified with [`RpcParameter::with_numeric_declaration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RpcTypeMetadata {
    /// Decimal/numeric precision.
    pub precision: Option<u8>,
    /// Decimal/numeric or temporal scale.
    pub scale: Option<u8>,
}

/// An encrypted RPC parameter value: the ciphertext (or `None` for an encrypted
/// NULL) plus the cipher metadata the server needs to decrypt it.
#[derive(Debug, Clone)]
pub(crate) struct EncryptedRpcValue {
    /// Ciphertext bytes, or `None` for a NULL value.
    pub(crate) ciphertext: Option<Vec<u8>>,
    /// Cipher metadata describing how the value was encrypted.
    pub(crate) metadata: RpcEncryptionMetadata,
    /// Whether preparing the plaintext substituted an unmappable character.
    pub(crate) had_conversion_loss: bool,
}

/// Wire-type selector for a data-at-execution (streamed) PLP parameter.
///
/// Limited to PLP types whose parameter header can be written before the total
/// value length is known. UDT carries its server-side identity because that
/// metadata precedes the PLP body in `TYPE_INFO`.
///
/// This selects the *wire* type only. The `@params` declaration can be narrowed
/// independently - see [`RpcParameter::with_streamed_declaration`] - so a
/// `varchar(10)` parameter still streams its body as `varchar(max)`.
///
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamedSqlType {
    /// Unicode MAX text.
    NVarcharMax,
    /// Single-byte MAX text.
    VarcharMax,
    /// MAX binary data.
    VarBinaryMax,
    /// XML data. Chunks must contain UTF-16LE bytes; the streaming client adds
    /// a BOM when absent and preserves exactly one when present.
    Xml,
    /// Native JSON data. Chunks contain UTF-8 bytes without a BOM.
    Json,
    /// CLR user-defined type data. Chunks are the opaque CLR-serialized payload.
    Udt(UdtTypeName),
}

impl StreamedSqlType {
    /// The equivalent materialized type. Also names the default `@params`
    /// declaration when the caller supplied no narrower one via
    /// [`RpcParameter::with_streamed_declaration`], so the declaration reuses
    /// the materialized `nvarchar(max)` / `varchar(max)` / `varbinary(max)`
    /// names rather than duplicating them.
    fn as_sql_type(&self) -> SqlType {
        match self {
            Self::NVarcharMax => SqlType::NVarcharMax(None),
            Self::VarcharMax => SqlType::VarcharMax(None),
            Self::VarBinaryMax => SqlType::VarBinaryMax(None),
            Self::Xml => SqlType::Xml(None),
            Self::Json => SqlType::Json(None),
            Self::Udt(type_name) => SqlType::Udt(type_name.clone(), None),
        }
    }

    fn validate(&self) -> TdsResult<()> {
        match self {
            Self::Udt(type_name) => type_name.validate(),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone)]
enum RpcValue {
    Materialized(SqlType),
    Streamed(StreamedSqlType),
    /// A data-at-execution value that is materialized after an earlier
    /// streamed parameter has reached the wire.
    Deferred(Box<SqlType>),
    /// A table-valued parameter whose rows are written after its metadata.
    StreamedTable(Box<StreamedTable>),
    /// Statement or `@params` text of a system procedure. Built only by
    /// [`RpcParameter::request_text`], so it is always positional, unnamed,
    /// unencrypted and never declared in `@params`.
    Text(RequestText),
}

/// The type and column metadata of a table-valued parameter streamed by row.
#[derive(Debug, Clone)]
struct StreamedTable {
    type_name: TvpTypeName,
    columns: Vec<TvpColumnDef>,
}

impl StreamedTable {
    fn validate(&self) -> TdsResult<()> {
        self.type_name.validate()?;
        validate_tvp_columns(&self.columns)
    }

    /// Writes everything that precedes the first row: the table type, its
    /// column metadata, and the end of the (empty) optional metadata. Callers
    /// validate first, before any part of the request is written.
    async fn write_header(
        &self,
        packet_writer: &mut PacketWriter<'_>,
        db_collation: &SqlCollation,
    ) -> TdsResult<()> {
        packet_writer
            .write_byte_async(TdsDataType::SqlTable as u8)
            .await?;
        write_tvp_type_name(packet_writer, &self.type_name).await?;
        write_tvp_column_metadata(packet_writer, &self.columns, db_collation).await?;
        write_tvp_order_unique(packet_writer, &[]).await
    }
}

/// Request text - a statement or an `@params` declaration - sent as an
/// `nvarchar(max)` value.
///
/// Kept as UTF-8 and transcoded to UTF-16LE straight into the packet, as
/// msodbcsql streams its command text, rather than materialized as a UTF-16
/// copy first. The wire bytes match the materialized `NVarcharMax` path.
///
/// Measured on construction, so callers build it before any round trip and
/// borrow [`Self::as_str`] for an Always Encrypted describe request.
#[derive(Debug, Clone)]
pub(crate) struct RequestText {
    text: String,
    /// UTF-16LE byte length: the single PLP chunk length.
    byte_len: u32,
}

impl RequestText {
    /// Fails only when the UTF-16 length overflows the `u32` chunk length
    /// (over 4 GiB). Text between 2 and 4 GiB still exceeds the server's
    /// `nvarchar(max)` limit and is rejected by the server instead.
    pub(crate) fn new(text: String) -> TdsResult<Self> {
        let byte_len = u32::try_from(utf16_byte_len(&text)).map_err(|_| {
            Error::UsageError(format!(
                "Request text exceeds the maximum PLP chunk size ({} bytes).",
                u32::MAX
            ))
        })?;
        Ok(Self { text, byte_len })
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    async fn write(
        &self,
        packet_writer: &mut PacketWriter<'_>,
        db_collation: &SqlCollation,
    ) -> TdsResult<()> {
        SqlType::NVarcharMax(None)
            .write_type_info(packet_writer, db_collation, None, None)
            .await?;
        packet_writer.write_u64_async(PLP_UNKNOWN_LEN).await?;
        // A zero-length chunk is the terminator, so empty text sends no chunk.
        if self.byte_len > 0 {
            packet_writer.write_u32_async(self.byte_len).await?;
            packet_writer.write_string_unicode_async(&self.text).await?;
        }
        packet_writer.write_u32_async(PLP_TERMINATOR).await
    }
}

/// Appends `(value)`. Formatting into a `String` cannot fail.
fn push_parenthesized(out: &mut String, value: impl std::fmt::Display) {
    let _ = write!(out, "({value})");
}

/// Length of `text` encoded as UTF-16LE. Every UTF-8 lead byte starts one
/// UTF-16 unit, and a four-byte sequence (lead byte `>= 0xF0`) becomes a
/// surrogate pair.
fn utf16_byte_len(text: &str) -> usize {
    let units = if text.is_ascii() {
        text.len()
    } else {
        text.bytes()
            .map(|byte| usize::from(byte & 0xC0 != 0x80) + usize::from(byte >= 0xF0))
            .sum()
    };
    units * 2
}

/// Whether `value` needs vector version 2 on the wire: a float16 vector, or a
/// table whose columns or rows hold one.
pub(crate) fn contains_float16(value: &SqlType) -> bool {
    match value {
        SqlType::Vector(value, _, base_type) => {
            *base_type == VectorBaseType::Float16
                || value
                    .as_ref()
                    .is_some_and(|v| v.base_type() == VectorBaseType::Float16)
        }
        SqlType::Table(_, Some(table)) => table
            .columns
            .iter()
            .map(|column| &column.column_type)
            .chain(table.rows.iter().flatten())
            .any(contains_float16),
        _ => false,
    }
}

pub(crate) fn float16_vector_version_error(version: u8) -> Error {
    Error::VectorVersionUnsupported {
        version,
        operation: crate::error::VectorOperation::Parameters,
    }
}

#[derive(Debug, Clone, Copy)]
struct NumericDeclaration {
    precision: u8,
    scale: u8,
}

/// A single parameter in a TDS RPC request.
///
/// Construct with [`RpcParameter::new`], supplying an optional name, status
/// flags, and a [`SqlType`] value. Named parameters (e.g. `Some("@id".into())`)
/// are matched by name on the server; positional parameters (`None`) are
/// matched by ordinal.
#[derive(Debug, Clone)]
pub struct RpcParameter {
    /// The name of the parameter, if applicable. For positional
    /// parameters, this will be `None`.
    pub(crate) name: Option<ParameterName>,

    /// Options for the parameter. This is a bitmask
    /// represents whether the parameter is input, output, or both, as well as the encryption setting.
    options: StatusFlags,

    /// The data type and value of the parameter.
    ///  This is used to determine how to serialize the value.
    value: RpcValue,

    /// Precision/scale for a value template that cannot carry them itself.
    /// Applied to wire `TYPE_INFO` and, absent an override, the SQL declaration.
    type_metadata: Option<RpcTypeMetadata>,

    /// A bound SQL numeric definition may differ from its incoming wire value.
    numeric_declaration: Option<NumericDeclaration>,

    /// `@params` declaration that differs from the value's wire type. See
    /// [`RpcParameter::with_streamed_declaration`].
    /// Cold metadata stays boxed to keep ordinary parameter arrays compact.
    streamed_declaration: Option<Box<SqlType>>,

    /// Optional encoded-byte limit imposed by the caller on a narrow string.
    /// This is independent of PLP framing and the SQL declaration.
    narrow_string_byte_limit: Option<usize>,

    /// When present, the parameter is sent encrypted (Always Encrypted): the
    /// ciphertext is serialized as a BIGVARBINARY with the ENCRYPTED status flag
    /// and a trailing CryptoMetaData block, bypassing the plaintext `value`.
    encrypted: Option<Box<EncryptedRpcValue>>,

    /// When `true`, the caller requires this parameter to be encrypted: if
    /// `sp_describe_parameter_encryption` reports the target column as not
    /// encrypted (or Always Encrypted is not enabled for the command), the
    /// driver fails rather than sending the value as plaintext. Mirrors .NET
    /// `SqlParameter.ForceColumnEncryption`; a client-side directive that is
    /// never sent on the wire.
    force_column_encryption: bool,

    /// Original one-based ODBC ordinal, when this RPC parameter was built by
    /// the ODBC driver.
    /// Zero means unavailable; ODBC descriptor ordinals fit in `SQLSMALLINT`.
    odbc_ordinal: u16,
}

impl RpcParameter {
    /// Creates a new RPC parameter.
    pub fn new(name: Option<String>, options: StatusFlags, value: SqlType) -> Self {
        Self::new_with_name(name.map(ParameterName::Text), options, value)
    }

    /// [`Self::new`] taking a [`ParameterName`], so a driver's generated
    /// `@Pn` names need no allocation.
    #[doc(hidden)]
    pub fn new_with_name(
        name: Option<ParameterName>,
        options: StatusFlags,
        value: SqlType,
    ) -> Self {
        Self {
            name,
            options,
            value: RpcValue::Materialized(value),
            type_metadata: None,
            numeric_declaration: None,
            streamed_declaration: None,
            narrow_string_byte_limit: None,
            encrypted: None,
            force_column_encryption: false,
            odbc_ordinal: 0,
        }
    }

    /// Creates a data-at-execution (streamed) RPC parameter.
    pub fn data_at_exec(
        name: Option<String>,
        options: StatusFlags,
        sql_type: StreamedSqlType,
    ) -> Self {
        Self::with_value(name, options, RpcValue::Streamed(sql_type))
    }

    /// Creates a table-valued parameter whose rows are supplied after the RPC
    /// opens, rather than materialized as a [`TvpTableData`](crate::datatypes::sql_tvp::TvpTableData).
    ///
    /// The type name and column metadata are written when the parameter opens.
    /// Rows then follow through
    /// [`TdsClient::write_streamed_tvp_cells`](crate::connection::tds_client::TdsClient::write_streamed_tvp_cells)
    /// and
    /// [`TdsClient::begin_streamed_tvp_cell`](crate::connection::tds_client::TdsClient::begin_streamed_tvp_cell),
    /// so client memory is bounded by the rows being written rather than by the
    /// whole table. Closing the parameter with no rows sends an empty table.
    pub fn data_at_exec_table(
        name: Option<String>,
        options: StatusFlags,
        type_name: TvpTypeName,
        columns: Vec<TvpColumnDef>,
    ) -> Self {
        Self::with_value(
            name,
            options,
            RpcValue::StreamedTable(Box::new(StreamedTable { type_name, columns })),
        )
    }

    fn with_value(name: Option<String>, options: StatusFlags, value: RpcValue) -> Self {
        Self {
            name: name.map(ParameterName::Text),
            options,
            value,
            type_metadata: None,
            numeric_declaration: None,
            streamed_declaration: None,
            narrow_string_byte_limit: None,
            encrypted: None,
            force_column_encryption: false,
            odbc_ordinal: 0,
        }
    }

    /// Creates a positional `nvarchar(max)` parameter carrying request text:
    /// a statement or an `@params` declaration.
    pub(crate) fn request_text(text: RequestText) -> Self {
        Self {
            name: None,
            options: StatusFlags::NONE,
            value: RpcValue::Text(text),
            type_metadata: None,
            numeric_declaration: None,
            streamed_declaration: None,
            narrow_string_byte_limit: None,
            encrypted: None,
            force_column_encryption: false,
            odbc_ordinal: 0,
        }
    }

    /// Associates the original ODBC ordinal with this RPC parameter for
    /// diagnostics. This is used when a TVP cell fails during wire
    /// serialization, where the RPC position may differ from the ODBC ordinal.
    #[doc(hidden)]
    pub fn with_odbc_ordinal(mut self, ordinal: usize) -> Self {
        self.odbc_ordinal = u16::try_from(ordinal).unwrap_or_default();
        self
    }

    /// Returns the original ODBC ordinal for an RPC parameter built by the
    /// ODBC driver.
    #[doc(hidden)]
    pub fn odbc_ordinal(&self) -> Option<usize> {
        (self.odbc_ordinal != 0).then_some(usize::from(self.odbc_ordinal))
    }

    pub(crate) fn tvp_parameter_ref(&self, fallback: TvpParameterRef) -> TvpParameterRef {
        self.odbc_ordinal()
            .map(TvpParameterRef::OdbcOrdinal)
            .or_else(|| {
                self.name
                    .as_ref()
                    .map(|name| TvpParameterRef::Name(name.to_string()))
            })
            .unwrap_or(fallback)
    }

    /// Declares this parameter as `declaration` in the `@params` string while
    /// its value keeps its own wire type.
    ///
    /// The two are independent: PLP framing needs an unknown-length opener, so
    /// a streamed parameter's wire `TYPE_INFO` is always a `max`, but the
    /// variable the value is assigned to can still be a bounded `varchar(n)`.
    /// That is how a streamed parameter honours `ColumnSize` without giving up
    /// chunking, and it is what msodbcsql sends (`odbc/sqlccmd.cpp:4676`
    /// passes `cbColDef` alongside `VARMAX_INDICATOR`).
    ///
    /// A materialized value accepts the same override, so a data-at-execution
    /// value collected before sending can keep its PLP framing under a legacy
    /// `text`, `ntext`, or `image` declaration.
    pub fn with_streamed_declaration(mut self, declaration: SqlType) -> Self {
        self.streamed_declaration = Some(Box::new(declaration));
        self
    }

    /// Limits a narrow string value by its encoded wire-byte length.
    ///
    /// This remains active for materialized PLP-framed values whose SQL
    /// declaration is `varchar(max)`, allowing an API layer to enforce its own
    /// length contract. Streamed values must enforce their running limit while
    /// supplying chunks and reject this builder at execution setup.
    pub fn with_narrow_string_byte_limit(mut self, maximum: usize) -> Self {
        self.narrow_string_byte_limit = Some(maximum);
        self
    }

    /// Returns `true` if this parameter's value is supplied via the
    /// data-at-execution (streamed) path.
    pub(crate) fn is_data_at_exec(&self) -> bool {
        matches!(
            self.value,
            RpcValue::Streamed(_) | RpcValue::Deferred(_) | RpcValue::StreamedTable(_)
        )
    }

    pub(crate) fn is_deferred_data_at_exec(&self) -> bool {
        matches!(self.value, RpcValue::Deferred(_))
    }

    /// Column metadata and diagnostic identity of a streamed table-valued
    /// parameter, or `None` for any other parameter.
    pub(crate) fn into_streamed_table(self) -> Option<(Vec<TvpColumnDef>, TvpParameterRef)> {
        let ordinal = self.odbc_ordinal();
        let RpcValue::StreamedTable(table) = self.value else {
            return None;
        };
        // Streamed parameters are validated as named before they open.
        let parameter = ordinal
            .map(TvpParameterRef::OdbcOrdinal)
            .unwrap_or_else(|| {
                TvpParameterRef::Name(
                    self.name
                        .map(ParameterName::into_string)
                        .unwrap_or_default(),
                )
            });
        Some((table.columns, parameter))
    }

    pub(crate) fn ensure_vector_version_supported(&self, version: u8) -> TdsResult<()> {
        if version >= 2 {
            return Ok(());
        }
        match &self.value {
            RpcValue::Materialized(value) if contains_float16(value) => {
                Err(float16_vector_version_error(version))
            }
            RpcValue::Deferred(value) if contains_float16(value) => {
                Err(float16_vector_version_error(version))
            }
            RpcValue::StreamedTable(table)
                if table
                    .columns
                    .iter()
                    .any(|column| contains_float16(&column.column_type)) =>
            {
                Err(float16_vector_version_error(version))
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn validate_streamed_configuration(&self) -> TdsResult<()> {
        if matches!(self.value, RpcValue::Streamed(_)) && self.narrow_string_byte_limit.is_some() {
            return Err(Error::UsageError(
                "Encoded-byte limits are not supported on streamed parameters; enforce the \
                 limit while supplying chunks or send a materialized value."
                    .to_string(),
            ));
        }
        Ok(())
    }

    pub(crate) fn streamed_sql_type(&self) -> Option<&StreamedSqlType> {
        match &self.value {
            RpcValue::Streamed(sql_type) => Some(sql_type),
            RpcValue::Materialized(_)
            | RpcValue::Deferred(_)
            | RpcValue::StreamedTable(_)
            | RpcValue::Text(_) => None,
        }
    }

    /// Returns a usage error if any parameter in `params` is data-at-execution
    /// (streamed). Call from every public entry point that accepts
    /// [`RpcParameter`]s other than
    /// [`TdsClient::begin_sp_executesql`](crate::connection::tds_client::TdsClient::begin_sp_executesql),
    /// which is the only method that understands the streamed lifecycle —
    /// every other path would otherwise either panic (see [`RpcParameter::value`])
    /// or serialize a parameter header with no value body and desync the
    /// connection.
    pub(crate) fn reject_data_at_exec<'p>(
        params: impl IntoIterator<Item = &'p RpcParameter>,
    ) -> TdsResult<()> {
        if params.into_iter().any(RpcParameter::is_data_at_exec) {
            return Err(Error::UsageError(
                "Data-at-execution parameters require begin_sp_executesql.".to_string(),
            ));
        }
        Ok(())
    }

    /// Supplies precision/scale for a value template that cannot carry them —
    /// a typed NULL `Decimal`/`Numeric` or `Time`/`DateTime2`/`DateTimeOffset`.
    ///
    /// By default this drives both the SQL declaration and wire `TYPE_INFO`.
    /// [`Self::with_numeric_declaration`] can specify a separate SQL target.
    pub fn with_type_metadata(mut self, metadata: RpcTypeMetadata) -> Self {
        self.type_metadata = Some(metadata);
        self
    }

    /// Marks a materialized value template as a data-at-execution parameter
    /// whose value will be supplied after earlier streamed parameters.
    ///
    /// The template determines the declaration, but is not serialized. The
    /// actual materialized value is written when the streamed RPC resumes.
    pub fn into_deferred_data_at_exec(mut self) -> TdsResult<Self> {
        let value = match self.value {
            RpcValue::Materialized(value) => value,
            _ => {
                return Err(Error::UsageError(
                    "Only a materialized parameter can be deferred.".to_string(),
                ));
            }
        };
        self.value = RpcValue::Deferred(Box::new(value));
        Ok(self)
    }

    /// Sets the SQL numeric target without changing the value or wire precision
    /// and scale. ODBC's IPD defines this target independently of its C buffer.
    pub fn with_numeric_declaration(mut self, precision: u8, scale: u8) -> TdsResult<Self> {
        if !matches!(
            self.value,
            RpcValue::Materialized(SqlType::Decimal(_) | SqlType::Numeric(_))
        ) {
            return Err(Error::UsageError(
                "A numeric declaration requires a decimal or numeric parameter".into(),
            ));
        }
        if !crate::datatypes::decoder::decimal_metadata_is_valid(precision, scale) {
            return Err(Error::UsageError(
                "Invalid numeric declaration precision or scale".into(),
            ));
        }
        self.numeric_declaration = Some(NumericDeclaration { precision, scale });
        Ok(self)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn sql_declaration(&self) -> TdsResult<String> {
        let mut declaration = String::new();
        self.write_sql_declaration(&mut declaration)?;
        Ok(declaration)
    }

    /// Appends one `@params` entry, `name type[ OUTPUT]`, for this parameter
    /// under `name`. Shared by every declaration list, including the Always
    /// Encrypted stored-procedure describe request.
    pub(crate) fn write_declaration_entry(&self, name: &str, out: &mut String) -> TdsResult<()> {
        out.push_str(name);
        out.push(' ');
        self.write_sql_declaration(out)?;
        // OUTPUT has to appear in the declaration as well as at the call
        // site; sp_executesql silently drops the value if either is missing.
        if self.is_output() {
            out.push_str(" OUTPUT");
        }
        Ok(())
    }

    fn write_sql_declaration(&self, out: &mut String) -> TdsResult<()> {
        if let Some(declaration) = &self.streamed_declaration {
            return Self::write_sql_name(declaration, self.type_metadata, out);
        }
        match &self.value {
            RpcValue::Materialized(value) => {
                let metadata = self
                    .numeric_declaration
                    .map_or(self.type_metadata, |declaration| {
                        Some(RpcTypeMetadata {
                            precision: Some(declaration.precision),
                            scale: Some(declaration.scale),
                        })
                    });
                Self::write_sql_name(value, metadata, out)
            }
            RpcValue::Deferred(value) => {
                let metadata = self
                    .numeric_declaration
                    .map_or(self.type_metadata, |declaration| {
                        Some(RpcTypeMetadata {
                            precision: Some(declaration.precision),
                            scale: Some(declaration.scale),
                        })
                    });
                Self::write_sql_name(value, metadata, out)
            }
            RpcValue::Streamed(streamed) => {
                Self::write_sql_name(&streamed.as_sql_type(), None, out)
            }
            RpcValue::StreamedTable(table) => {
                Self::write_tvp_sql_name(&table.type_name, out);
                Ok(())
            }
            RpcValue::Text(_) => Self::write_sql_name(&SqlType::NVarcharMax(None), None, out),
        }
    }

    /// Requires this parameter to be encrypted under Always Encrypted.
    ///
    /// When set, the driver fails with a usage error if the server reports the
    /// target column as not encrypted, or if Always Encrypted is not enabled for
    /// the command — instead of silently sending the value as plaintext. This
    /// defends against a compromised or misconfigured server downgrading a
    /// parameter to harvest its plaintext. Mirrors .NET
    /// `SqlParameter.ForceColumnEncryption`.
    pub fn with_force_column_encryption(mut self, force: bool) -> Self {
        self.force_column_encryption = force;
        self
    }

    /// Returns `true` if the caller required this parameter to be encrypted.
    pub(crate) fn force_column_encryption(&self) -> bool {
        self.force_column_encryption
    }

    /// Get the SQL type name from a SqlType value for use in parameter declarations.
    /// This is used to build the parameter list string for sp_executesql and sp_prepare.
    ///
    /// `metadata` supplies precision/scale for a value template that cannot
    /// carry them itself (a typed NULL `decimal`, `time`, ...); pass `None` when
    /// the value speaks for itself.
    ///
    /// Returns [`Error::ImplementationError`] if the `SqlType` maps to a [`TdsDataType`]
    /// variant that has no SQL declaration name (see [`TdsDataType::get_meta_type_name`]).
    #[cfg(any(test, fuzzing))]
    pub fn get_sql_name(value: &SqlType, metadata: Option<RpcTypeMetadata>) -> TdsResult<String> {
        let mut name = String::new();
        Self::write_sql_name(value, metadata, &mut name)?;
        Ok(name)
    }

    /// Appends the declaration type name of `value` to `out`, spelled as
    /// msodbcsql spells it (`CRPCSQLSender::SendParamList`, `sqlccmd.cpp`):
    /// `nvarchar(max)`, `decimal(p,s)`, `vector(n, float16)`. The single
    /// formatter behind every `@params` declaration.
    fn write_sql_name(
        value: &SqlType,
        metadata: Option<RpcTypeMetadata>,
        out: &mut String,
    ) -> TdsResult<()> {
        // Table-valued parameters are declared by their schema-qualified table
        // type name with the mandatory `READONLY` suffix, not via a base TDS
        // type name (which `get_meta_type_name` would reject for `SqlTable`).
        if let SqlType::Table(type_name, _) = value {
            Self::write_tvp_sql_name(type_name, out);
            return Ok(());
        }

        // A UDT is declared by its own server-side type name, for the same
        // reason: `udt` is a TDS wire type, not something `sp_executesql` can
        // resolve.
        if let SqlType::Udt(type_name, _) = value {
            Self::write_udt_sql_name(type_name, out);
            return Ok(());
        }

        // For nullable types, we need to check the actual datatype to derive the name.
        let tds_type = TdsDataType::from(value);
        out.push_str(tds_type.get_meta_type_name()?);

        match value {
            SqlType::NVarcharMax(_) | SqlType::VarBinaryMax(_) | SqlType::VarcharMax(_) => {
                out.push_str("(max)");
            }
            SqlType::Varchar(_, len) | SqlType::VarBinary(_, len) | SqlType::NVarchar(_, len) => {
                // The user may have specified an large length length.
                // But we will send it across without tampering and let the server handle it.
                // We want to send the length as a string based on the intention of API usage, so
                // that the intention of the user is translated. The same params will also be used by server
                // for prepared statements. Hence we shouldn't try to be intelligent here.
                if (*len > 8000
                    && matches!(value, SqlType::Varchar(_, _) | SqlType::VarBinary(_, _)))
                    || (*len > 4000 && matches!(value, SqlType::NVarchar(_, _)))
                {
                    out.push_str("(max)");
                } else {
                    push_parenthesized(out, len);
                }
            }
            // Binary, Char and NChar declare their length: `binary(N)`, `char(N)`, `nchar(N)`.
            SqlType::Binary(_, len) | SqlType::Char(_, len) | SqlType::NChar(_, len) => {
                push_parenthesized(out, len);
            }
            // Temporal types declare their scale, from the metadata, then the
            // value, then the default.
            SqlType::Time(time) => {
                let scale = metadata
                    .and_then(|m| m.scale)
                    .or_else(|| time.as_ref().map(|time| time.get_scale()))
                    .unwrap_or(DEFAULT_VARTIME_SCALE);
                push_parenthesized(out, scale);
            }
            SqlType::DateTime2(datetime2) => {
                let scale = metadata
                    .and_then(|m| m.scale)
                    .or_else(|| datetime2.as_ref().map(|val| val.time.get_scale()))
                    .unwrap_or(DEFAULT_VARTIME_SCALE);
                push_parenthesized(out, scale);
            }
            SqlType::DateTimeOffset(datetimeoffset) => {
                let scale = metadata
                    .and_then(|m| m.scale)
                    .or_else(|| {
                        datetimeoffset
                            .as_ref()
                            .map(|val| val.datetime2.time.get_scale())
                    })
                    .unwrap_or(DEFAULT_VARTIME_SCALE);
                push_parenthesized(out, scale);
            }
            SqlType::Decimal(value) | SqlType::Numeric(value) => {
                let (precision, scale) = match (metadata, value) {
                    (
                        Some(RpcTypeMetadata {
                            precision: Some(precision),
                            scale,
                        }),
                        _,
                    ) => (precision, scale.unwrap_or(0)),
                    (_, Some(parts)) => (parts.precision, parts.scale),
                    _ => (18, 10),
                };
                push_parenthesized(out, format_args!("{precision},{scale}"));
            }
            // `vector(N)` implies the float32 base type; float16 must be spelled
            // out explicitly (msodbcsql `Sql/Ntdbms/sqlncli/odbc/sqlccmd.cpp`).
            SqlType::Vector(_, dims, base_type) => match base_type {
                VectorBaseType::Float32 => push_parenthesized(out, dims),
                VectorBaseType::Float16 => {
                    push_parenthesized(out, format_args!("{dims}, float16"));
                }
            },
            _ => {}
        }
        Ok(())
    }

    /// Appends `[part]`, doubling any `]` inside it.
    fn write_quoted_part(part: &str, out: &mut String) {
        out.push('[');
        for (index, piece) in part.split(']').enumerate() {
            if index > 0 {
                out.push_str("]]");
            }
            out.push_str(piece);
        }
        out.push(']');
    }

    /// Writes a table-valued parameter's declaration name for `sp_executesql`,
    /// e.g. `[dbo].[MyType] READONLY`.
    ///
    /// An absent schema resolves against the caller's default schema.
    /// The catalog/database part is intentionally omitted: SQL Server
    /// forbids cross-database TVP types in parameter declarations. The
    /// `READONLY` suffix is mandatory for TVP parameters.
    fn write_tvp_sql_name(type_name: &TvpTypeName, out: &mut String) {
        if let Some(schema) = type_name
            .schema_name
            .as_deref()
            .filter(|name| !name.is_empty())
        {
            Self::write_quoted_part(schema, out);
            out.push('.');
        }
        Self::write_quoted_part(&type_name.type_name, out);
        out.push_str(" READONLY");
    }

    /// Writes a UDT's declaration name for `sp_executesql`, e.g.
    /// `[dbo].[Point]`.
    ///
    /// Only the parts the application supplied are emitted, so an unqualified
    /// name stays unqualified and resolves against the current database and
    /// default schema. msodbcsql builds the same one-, two-, or three-part
    /// quoted name here (`sqlccmd.cpp:7485-7505`); unlike a TVP there is no
    /// `READONLY` suffix and the catalog part is legal.
    ///
    /// A catalog with no schema keeps the slot empty (`[db]..[Point]`) rather
    /// than naming a schema: T-SQL reads the empty slot as the caller's default
    /// schema, which is what an omitted part means. Substituting `dbo` would
    /// silently pick a different type for a caller whose default is not `dbo`.
    /// msodbcsql lands on the same text - it quotes the absent schema to the
    /// empty string and prints all three parts (`clntcomn.h:281`).
    fn write_udt_sql_name(type_name: &UdtTypeName, out: &mut String) {
        // `write_b_varchar` gives an empty part and an absent one the same
        // zero-length encoding, so the declaration has to read them the same
        // way too - otherwise `Some(String::new())` declares `[]` against a
        // header that named nothing, and the execute fails.
        let db = type_name.db_name.as_deref().filter(|s| !s.is_empty());
        let schema = type_name.schema_name.as_deref().filter(|s| !s.is_empty());
        if let Some(db) = db {
            Self::write_quoted_part(db, out);
            out.push('.');
            if let Some(schema) = schema {
                Self::write_quoted_part(schema, out);
            }
            out.push('.');
        } else if let Some(schema) = schema {
            Self::write_quoted_part(schema, out);
            out.push('.');
        }
        Self::write_quoted_part(&type_name.type_name, out);
    }

    /// The B_VARCHAR count for a parameter name: one byte holding the number
    /// of UTF-16 units ([MS-TDS] 2.2.5.2.2 gives B_VARCHAR lengths in Unicode
    /// characters, and the name is written as UTF-16LE). Shared by
    /// [`Self::validate_named_before_send`] and the write path in `serialize`,
    /// so the bound and the emitted count cannot drift.
    fn name_char_count(name: &str) -> TdsResult<u8> {
        u8::try_from(name.encode_utf16().count())
            .ok()
            .filter(|&count| count <= MAX_PARAM_NAME_UTF16_UNITS)
            .ok_or_else(|| {
                Error::UsageError(format!(
                    "Parameter name is too long. Maximum length is {MAX_PARAM_NAME_UTF16_UNITS} UTF-16 code units."
                ))
            })
    }

    /// Validates whatever must be correct before *any* byte of this parameter
    /// reaches the wire.
    ///
    /// Delegates to [`SqlType::validate_for_send`], which owns the per-type
    /// rules. Those checks also run inside `write_type_info`, but by then
    /// `serialize` has already written this parameter's name and status flags,
    /// and `PacketWriter` sends on overflow - so in a multi-parameter RPC an
    /// earlier parameter may have flushed whole packets. Checking here, before
    /// the RPC writes anything, is what keeps invalid local input a local
    /// failure rather than a half-sent request needing cancel-and-drain.
    ///
    /// The name is checked separately by [`Self::validate_named_before_send`],
    /// since only the named path writes it.
    pub(crate) fn validate_before_send(&self, db_collation: &SqlCollation) -> TdsResult<()> {
        match &self.value {
            RpcValue::Materialized(value) => {
                value.validate_for_send(db_collation, self.narrow_string_byte_limit)
            }
            RpcValue::Deferred(value) => {
                value.validate_for_send(db_collation, self.narrow_string_byte_limit)
            }
            RpcValue::Streamed(streamed) => streamed.validate(),
            RpcValue::StreamedTable(table) => table.validate(),
            // Measured when built, before any RPC could write.
            RpcValue::Text(_) => Ok(()),
        }
    }

    /// [`Self::validate_before_send`] plus the parameter-name bound, for a
    /// parameter the RPC will serialize through its *named* path.
    ///
    /// Kept apart because `serialize` only writes - and only length-checks -
    /// the name when it is not positional, so validating it unconditionally
    /// would reject a positional parameter whose unused name happens to be
    /// overlong.
    pub(crate) fn validate_named_before_send(&self, db_collation: &SqlCollation) -> TdsResult<()> {
        // `@P65535` is the longest ordinal name; rendering one per parameter per
        // execute just to measure it would cost more than the check.
        if let Some(ParameterName::Text(name)) = &self.name {
            Self::name_char_count(name)?;
        }
        self.validate_before_send(db_collation)
    }

    /// Encoded length of this parameter in positional form when the
    /// synchronous fast paths can write it; see [`SqlType::rpc_inline`].
    #[cfg(test)]
    pub(crate) fn positional_inline_len(&self) -> Option<usize> {
        self.inline_value().map(|value| 2 + value.encoded_len())
    }

    fn inline_value(&self) -> Option<RpcInlineValue<'_>> {
        match &self.value {
            RpcValue::Materialized(value) if self.encrypted.is_none() => {
                // The limit only constrains narrow strings; fitting stays async.
                if self.narrow_string_byte_limit.is_some() && matches!(value, SqlType::Varchar(..))
                {
                    return None;
                }
                value.rpc_inline(self.type_metadata)
            }
            _ => None,
        }
    }

    /// Writes this parameter in positional form without awaiting when it is
    /// [`SqlType::rpc_inline`]-eligible and ends strictly before the packet
    /// boundary. Otherwise returns `false` having written nothing, so the
    /// caller's async [`Self::serialize`] owns every flush, error and EOM.
    pub(crate) fn try_write_positional_within_packet(
        &self,
        packet_writer: &mut PacketWriter<'_>,
        db_collation: &SqlCollation,
    ) -> bool {
        let Some(value) = self.inline_value() else {
            return false;
        };
        if !packet_writer.has_space(2 + value.encoded_len() + 1) {
            return false;
        }
        packet_writer.write_bytes_within_packet(&[0, self.options.bits()]);
        value.write(packet_writer, db_collation);
        true
    }

    /// Serializes the RPC parameter into the provided `PacketWriter`.
    /// The `encoder` is used to encode the parameter value based on its data type.
    /// The `db_collation` is used for string types to determine the collation.
    /// The `is_positional` flag indicates whether the parameter is positional or named.
    #[inline]
    pub(crate) async fn serialize(
        &self,
        packet_writer: &mut PacketWriter<'_>,
        db_collation: &SqlCollation,
        is_positional: bool,
        encoder: &GenericEncoder,
    ) -> TdsResult<()> {
        debug_assert!(
            !matches!(self.value, RpcValue::Text(_))
                || (is_positional && self.name.is_none() && self.encrypted.is_none()),
            "request text is always positional, unnamed and plaintext"
        );
        let options_written = is_positional
            && self.encrypted.is_none()
            && matches!(self.value, RpcValue::Materialized(_) | RpcValue::Text(_));
        // If the parameter is positional, then we dont need to write the name.
        if is_positional {
            // Indicates that the parameter name is 0 length, since this is
            // a positional parameter.
            if options_written {
                packet_writer
                    .write_fixed_bytes(&[0, self.options.bits()])
                    .await?;
            } else {
                packet_writer.write_byte_async(0).await?;
            }
        } else {
            match self.name {
                Some(ref name) => {
                    let name = name.render();
                    let name_length = Self::name_char_count(&name)?;
                    packet_writer.write_byte_async(name_length).await?;
                    packet_writer.write_string_unicode_async(&name).await?;
                }
                None => {
                    // Since this is not a positional parameter,
                    // we expect that a name is provided.
                    // If it is not provided, then the called made a mistake.
                    // Since this is a programming error, we can panic.
                    unreachable!(
                        "Parameter name is None for a non-positional parameter. Unexpected implemetation path"
                    );
                }
            }
        }

        // Data-at-execution: the value is streamed later in chunks. Reuse the
        // exact opening the atomic PLP path emits — status byte and TYPE_INFO —
        // and stop *before* the PLP length field. The length field (the
        // unknown-length opener `PLP_UNKNOWN_LEN`, or `PLP_NULL`), the value
        // chunks and the terminator are written afterwards by the streaming
        // driver. Deferring the length field is what lets a streamed parameter
        // still resolve to NULL before any data is sent. This is the write
        // analogue of the incremental read's pause point: the same serialize
        // method, parked partway through the value.
        if let RpcValue::Streamed(st) = &self.value {
            if self.encrypted.is_some() {
                return Err(Error::UsageError(
                    "Encrypted parameters cannot be streamed incrementally.".to_string(),
                ));
            }
            packet_writer.write_byte_async(self.options.bits()).await?;
            st.as_sql_type()
                .write_type_info(packet_writer, db_collation, None, None)
                .await?;
            return Ok(());
        }

        // A streamed table stops after its metadata, where the first row token
        // would follow; the rows and the end token are written by the streaming
        // driver.
        if let RpcValue::StreamedTable(table) = &self.value {
            if self.encrypted.is_some() {
                return Err(Error::UsageError(
                    "Encrypted parameters cannot be streamed incrementally.".to_string(),
                ));
            }
            packet_writer.write_byte_async(self.options.bits()).await?;
            return table.write_header(packet_writer, db_collation).await;
        }

        // Encrypted parameters bypass the normal value encoder: the ciphertext
        // is sent as a BIGVARBINARY with the ENCRYPTED status flag and a
        // trailing CryptoMetaData block (Always Encrypted).
        if let Some(encrypted) = &self.encrypted {
            self.write_encrypted(packet_writer, db_collation, encrypted)
                .await?;
            return Ok(());
        }

        // Write the options byte.
        if !options_written {
            packet_writer.write_byte_async(self.options.bits()).await?;
        }

        let value = match &self.value {
            RpcValue::Materialized(value) => value,
            RpcValue::Text(text) => return text.write(packet_writer, db_collation).await,
            RpcValue::Deferred(_) => {
                return Err(Error::UsageError(
                    "Deferred data-at-execution parameters must be supplied when their streamed RPC resumes."
                        .to_string(),
                ));
            }
            RpcValue::Streamed(_) | RpcValue::StreamedTable(_) => {
                unreachable!("streamed value handled above")
            }
        };
        encoder
            .encode_sqlvalue(
                packet_writer,
                value,
                db_collation,
                self.type_metadata,
                self.narrow_string_byte_limit,
            )
            .await?;
        Ok(())
    }

    /// Marks this parameter as encrypted, supplying the ciphertext (or `None`
    /// for an encrypted NULL) and the cipher metadata. When set, [`serialize`]
    /// writes the value as a BIGVARBINARY with the ENCRYPTED status flag and a
    /// trailing CryptoMetaData block instead of encoding the plaintext value.
    pub(crate) fn set_encrypted(
        &mut self,
        ciphertext: Option<Vec<u8>>,
        metadata: RpcEncryptionMetadata,
        had_conversion_loss: bool,
    ) {
        self.encrypted = Some(Box::new(EncryptedRpcValue {
            ciphertext,
            metadata,
            had_conversion_loss,
        }));
    }

    /// Returns the parameter's plaintext value. Used by the parameter-encryption
    /// path to normalize and encrypt the value before sending.
    ///
    /// # Errors
    /// Returns a usage error for a data-at-execution (streamed) parameter:
    /// callers must guard with [`RpcParameter::reject_data_at_exec`] before
    /// reaching a path that calls this, since streamed values are only
    /// supported via `begin_sp_executesql`.
    pub(crate) fn value(&self) -> TdsResult<&SqlType> {
        match &self.value {
            RpcValue::Materialized(value) => Ok(value),
            RpcValue::Text(_) => Err(Error::ImplementationError(
                "Request text has no SqlType value.".to_string(),
            )),
            RpcValue::Streamed(_) | RpcValue::Deferred(_) | RpcValue::StreamedTable(_) => {
                Err(Error::UsageError(
                    "Data-at-execution parameters are only supported via begin_sp_executesql."
                        .to_string(),
                ))
            }
        }
    }

    pub(crate) fn value_for_encryption(
        &self,
        db_collation: &SqlCollation,
    ) -> TdsResult<(Cow<'_, SqlType>, bool)> {
        let value = self.value()?;
        let Some((Some(original), context)) = value.narrow_string_parts(db_collation) else {
            return Ok((Cow::Borrowed(value), false));
        };
        let (bytes, had_loss) = TdsValueSerializer::narrow_string_bytes(
            original,
            &context,
            self.narrow_string_byte_limit,
        )?;

        // Every borrow is a prefix of the value's own bytes, so an unchanged
        // length means the value already is its plaintext.
        let bytes = match bytes {
            Cow::Borrowed(bytes) if bytes.len() == original.bytes.len() => {
                return Ok((Cow::Borrowed(value), had_loss));
            }
            Cow::Borrowed(bytes) => bytes.to_vec(),
            std::borrow::Cow::Owned(bytes) => bytes,
        };
        let sql_string = SqlString::new(bytes, EncodingType::LcidBased(*db_collation));
        let fitted = match value {
            SqlType::Varchar(_, length) => SqlType::Varchar(Some(sql_string), *length),
            SqlType::VarcharMax(_) => SqlType::VarcharMax(Some(sql_string)),
            SqlType::Char(_, length) => SqlType::Char(Some(sql_string), *length),
            SqlType::Text(_) => SqlType::Text(Some(sql_string)),
            _ => return Ok((Cow::Borrowed(value), false)),
        };
        Ok((Cow::Owned(fitted), had_loss))
    }

    /// Returns `true` when the parameter is passed by reference (an output or
    /// input/output parameter). Used when building the
    /// `sp_describe_parameter_encryption` request for a stored procedure, where
    /// output parameters must be marked `OUTPUT` in both the `EXEC` statement
    /// and the parameter declaration.
    pub(crate) fn is_output(&self) -> bool {
        self.options.contains(StatusFlags::BY_REF_VALUE)
    }

    /// Serializes the parameter's value in its encrypted form: the ENCRYPTED
    /// status flag, a BIGVARBINARY TYPE_INFO carrying the ciphertext, the
    /// plaintext base TYPE_INFO, and the trailing CryptoMetaData block.
    /// Encrypted values carry no collation. Mirrors JDBC
    /// `writeEncryptedRPCByteArray` + `writeCryptoMetaData` and dotnet
    /// `WriteEncryptionMetadata` (MS-TDS 2.2.6.6).
    async fn write_encrypted(
        &self,
        packet_writer: &mut PacketWriter<'_>,
        db_collation: &SqlCollation,
        encrypted: &EncryptedRpcValue,
    ) -> TdsResult<()> {
        // Always mark the parameter encrypted, preserving any output flag.
        let status = self.options | StatusFlags::ENCRYPTED;
        packet_writer.write_byte_async(status.bits()).await?;

        // The ciphertext is transmitted as BIGVARBINARY.
        packet_writer
            .write_byte_async(TdsDataType::BigVarBinary as u8)
            .await?;

        Self::write_encrypted_value(packet_writer, encrypted.ciphertext.as_deref()).await?;

        // The CryptoMetaData is preceded by the plaintext base TYPE_INFO so the
        // server knows the underlying type of the encrypted value. Always
        // Encrypted requires this base type to match the encrypted column
        // exactly (the server performs no implicit conversion for encrypted
        // operands). On the normal RPC path a `bit` value is sent as `INTN(1)`,
        // which the server reads as `tinyint`; for an encrypted `bit` parameter
        // that mismatch raises an "operand type clash" against a `bit` column,
        // so `bit` must be written as `BITN` here instead.
        match self.value()? {
            SqlType::Bit(_) => {
                packet_writer
                    .write_byte_async(TdsDataType::BitN as u8)
                    .await?;
                packet_writer.write_byte_async(1u8).await?;
            }
            other => {
                other
                    .write_type_info(packet_writer, db_collation, None, None)
                    .await?;
            }
        }
        Self::write_crypto_metadata(packet_writer, &encrypted.metadata).await?;
        if encrypted.had_conversion_loss {
            packet_writer.note_code_page_conversion_loss();
        }
        Ok(())
    }

    /// Writes the BIGVARBINARY max-length, actual-length, and value bytes for an
    /// encrypted parameter. Short values (<= 8000 bytes) are written inline;
    /// longer values use PLP chunked encoding. A `None` value is written as a
    /// NULL (actual length `-1`).
    async fn write_encrypted_value(
        packet_writer: &mut PacketWriter<'_>,
        value: Option<&[u8]>,
    ) -> TdsResult<()> {
        let len = value.map_or(0, <[u8]>::len);
        let is_short = len <= SHORT_VARTYPE_MAX_BYTES;

        // Declared max length: 8000 for short values, PLP sentinel otherwise.
        if is_short {
            packet_writer
                .write_u16_async(SHORT_VARTYPE_MAX_BYTES as u16)
                .await?;
        } else {
            packet_writer.write_u16_async(SQL_USHORTVARMAXLEN).await?;
        }

        match value {
            // NULL value: actual length of -1.
            None => packet_writer.write_i16_async(-1).await?,
            Some(bytes) if is_short => {
                packet_writer.write_u16_async(len as u16).await?;
                if len > 0 {
                    packet_writer.write_async(bytes).await?;
                }
            }
            Some(bytes) => {
                // PLP: 8-byte total length, then a single length-prefixed chunk,
                // then the PLP terminator (4 zero bytes). The chunk length is a
                // `u32`, so a value larger than `u32::MAX` cannot be expressed
                // as one chunk — guard rather than truncate `len as u32` and
                // emit a corrupt PLP stream.
                if len > u32::MAX as usize {
                    return Err(crate::error::Error::ColumnEncryptionError(format!(
                        "encrypted value length {len} exceeds the maximum PLP chunk size ({})",
                        u32::MAX
                    )));
                }
                packet_writer.write_u64_async(len as u64).await?;
                packet_writer.write_u32_async(len as u32).await?;
                packet_writer.write_async(bytes).await?;
                packet_writer.write_u32_async(0).await?;
            }
        }
        Ok(())
    }

    /// Writes the CryptoMetaData block for an encrypted parameter. Mirrors JDBC
    /// `writeCryptoMetaData` (MS-TDS 2.2.6.6).
    async fn write_crypto_metadata(
        packet_writer: &mut PacketWriter<'_>,
        metadata: &RpcEncryptionMetadata,
    ) -> TdsResult<()> {
        packet_writer
            .write_byte_async(metadata.cipher_algorithm_id)
            .await?;
        packet_writer
            .write_byte_async(metadata.encryption_type)
            .await?;
        packet_writer.write_i32_async(metadata.database_id).await?;
        packet_writer.write_i32_async(metadata.cek_id).await?;
        packet_writer.write_i32_async(metadata.cek_version).await?;
        packet_writer.write_async(&metadata.cek_md_version).await?;
        packet_writer
            .write_byte_async(metadata.normalization_rule_version)
            .await?;
        Ok(())
    }

    /// Inspect the owned value in fuzzing and cross-crate binding tests.
    #[cfg(any(fuzzing, feature = "test-util"))]
    pub fn get_value(&self) -> TdsResult<&SqlType> {
        self.value()
    }
}

/// Inspect parameter direction flags without exposing them in the production API.
#[cfg(feature = "test-util")]
pub fn rpc_parameter_status(parameter: &RpcParameter) -> StatusFlags {
    parameter.options
}

/// Builds the `@params` declaration of `named_params`, in order, into
/// `params_list`: `@P1 int,@P2 nvarchar(40) OUTPUT`. This is msodbcsql's
/// format (`CRPCSQLSender::SendParamList`): `,` between entries, no trailing
/// space. Unnamed parameters are skipped.
#[cfg(fuzzing)]
pub fn build_parameter_list_string<'p>(
    named_params: impl IntoIterator<Item = &'p RpcParameter>,
    params_list: &mut String,
) -> TdsResult<()> {
    build_parameter_list_string_impl(named_params, params_list)
}

#[cfg(not(fuzzing))]
pub(crate) fn build_parameter_list_string<'p>(
    named_params: impl IntoIterator<Item = &'p RpcParameter>,
    params_list: &mut String,
) -> TdsResult<()> {
    build_parameter_list_string_impl(named_params, params_list)
}

/// Typical declaration length per parameter (`@P123 smallint,`), enough that
/// common lists build without regrowing.
const DECLARATION_BYTES_PER_PARAMETER: usize = 16;

fn build_parameter_list_string_impl<'p>(
    named_params: impl IntoIterator<Item = &'p RpcParameter>,
    params_list: &mut String,
) -> TdsResult<()> {
    let named_params = named_params.into_iter();
    params_list.reserve(named_params.size_hint().0 * DECLARATION_BYTES_PER_PARAMETER);
    let mut first_param = true;
    for param in named_params {
        if let Some(param_name) = &param.name {
            if first_param {
                first_param = false;
            } else {
                params_list.push(',');
            }
            param.write_declaration_entry(&param_name.render(), params_list)?;
        }
    }
    Ok(())
}

impl From<&SqlType> for TdsDataType {
    fn from(value: &SqlType) -> TdsDataType {
        match value {
            SqlType::Bit(_) => TdsDataType::Bit,
            SqlType::TinyInt(_) => TdsDataType::Int1,
            SqlType::SmallInt(_) => TdsDataType::Int2,
            SqlType::Int(_) => TdsDataType::Int4,
            SqlType::BigInt(_) => TdsDataType::Int8,
            SqlType::Real(_) => TdsDataType::Flt4,
            SqlType::Float(_) => TdsDataType::Flt8,
            SqlType::Decimal(_) => TdsDataType::DecimalN,
            SqlType::Numeric(_) => TdsDataType::NumericN,
            SqlType::NVarchar(_, _) => TdsDataType::NVarChar,
            SqlType::VarBinary(_, _) => TdsDataType::BigVarBinary,
            SqlType::Binary(_, _) => TdsDataType::BigBinary,
            SqlType::Char(_, _) => TdsDataType::Char,
            SqlType::NChar(_, _) => TdsDataType::NChar,
            SqlType::Text(_) => TdsDataType::Text,
            SqlType::NText(_) => TdsDataType::NText,
            SqlType::Image(_) => TdsDataType::Image,
            SqlType::Json(_) => TdsDataType::Json,
            SqlType::Money(_) => TdsDataType::Money,
            SqlType::SmallMoney(_) => TdsDataType::Money4,
            SqlType::Time(_) => TdsDataType::TimeN,
            SqlType::DateTime2(_) => TdsDataType::DateTime2N,
            SqlType::DateTimeOffset(_) => TdsDataType::DateTimeOffsetN,
            SqlType::SmallDateTime(_) => TdsDataType::DateTim4,
            SqlType::NVarcharMax(_) => TdsDataType::NVarChar,
            SqlType::Varchar(_, _) => TdsDataType::VarChar,
            SqlType::VarcharMax(_) => TdsDataType::VarChar,
            SqlType::VarBinaryMax(_) => TdsDataType::VarBinary,
            SqlType::Xml(_) => TdsDataType::Xml,
            SqlType::Udt(_, _) => TdsDataType::Udt,
            SqlType::Uuid(_) => TdsDataType::Guid,
            SqlType::DateTime(_) => TdsDataType::DateTime,
            SqlType::Date(_) => TdsDataType::DateN,
            SqlType::Vector(_, _, _) => TdsDataType::Vector,
            SqlType::Variant(_) => TdsDataType::SsVariant,
            SqlType::Table(_, _) => TdsDataType::SqlTable,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::PLP_UNKNOWN_LEN;
    use crate::core::TdsResult;
    use crate::datatypes::sql_string::{EncodingType, SqlString};
    use crate::datatypes::sqltypes::SqlType;
    use crate::error::Error;
    use crate::message::parameters::rpc_parameters::{
        EncryptedRpcValue, RpcEncryptionMetadata, RpcParameter, RpcTypeMetadata, StatusFlags,
        StreamedSqlType, build_parameter_list_string,
    };

    use crate::datatypes::encoder::GenericEncoder;
    use crate::datatypes::sql_udt::UdtTypeName;
    use crate::io::packet_writer::PacketWriter;
    use crate::io::packet_writer::tests::MockNetworkWriter;
    use crate::message::messages::PacketType;
    use crate::token::tokens::SqlCollation;
    use futures::executor::block_on;

    #[test]
    fn encrypted_narrow_value_uses_the_fitted_wire_plaintext() {
        let collation = SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0x40,
            sort_id: 0,
        };
        let parameter = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Varchar(
                Some(crate::datatypes::sql_string::SqlString::from_utf8_string(
                    "é ".to_string(),
                )),
                2,
            ),
        );

        let (fitted, had_loss) = parameter.value_for_encryption(&collation).unwrap();
        assert!(!had_loss);
        let SqlType::Varchar(Some(value), 2) = fitted.as_ref() else {
            panic!("expected a fitted varchar(2)");
        };
        assert_eq!(value.bytes, "é".as_bytes());

        let SqlType::Varchar(Some(original), 2) = parameter.value().unwrap() else {
            panic!("expected the original varchar(2)");
        };
        assert_eq!(original.to_utf8_string(), "é ");
    }

    #[test]
    fn encrypted_narrow_value_preserves_conversion_loss() {
        let collation = SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 52,
        };
        let parameter = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Varchar(
                Some(crate::datatypes::sql_string::SqlString::from_utf8_string(
                    "日".to_string(),
                )),
                1,
            ),
        );

        let (fitted, had_loss) = parameter.value_for_encryption(&collation).unwrap();
        let SqlType::Varchar(Some(value), 1) = fitted.as_ref() else {
            panic!("expected a fitted varchar(1)");
        };
        assert_eq!(value.bytes, b"?");
        assert!(had_loss);
    }

    #[test]
    fn encrypted_preencoded_narrow_value_stays_borrowed() {
        let collation = SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 52,
        };
        let parameter = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Varchar(
                Some(SqlString::new(
                    b"cafe".to_vec(),
                    EncodingType::LcidBased(collation),
                )),
                4,
            ),
        );

        let (value, had_loss) = parameter.value_for_encryption(&collation).unwrap();
        assert!(matches!(value, Cow::Borrowed(_)));
        assert!(!had_loss);
    }

    /// ASCII text is its own code-page plaintext, so it is encrypted from the
    /// application's bytes without a copy (AB#47576); fitting still copies.
    #[test]
    fn encrypted_ascii_utf8_value_stays_borrowed_unless_fitted() {
        let collation = SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 52,
        };
        let utf8 = |text: &str| {
            SqlType::Varchar(
                Some(SqlString::new(text.as_bytes().to_vec(), EncodingType::Utf8)),
                3,
            )
        };

        let parameter = RpcParameter::new(Some("@p".to_string()), StatusFlags::NONE, utf8("abc"));
        let (value, had_loss) = parameter.value_for_encryption(&collation).unwrap();
        let Cow::Borrowed(SqlType::Varchar(Some(borrowed), 3)) = value else {
            panic!("expected the value itself");
        };
        assert_eq!(borrowed.bytes, b"abc");
        assert!(!had_loss);

        let parameter = RpcParameter::new(Some("@p".to_string()), StatusFlags::NONE, utf8("ab  "));
        let (value, _) = parameter.value_for_encryption(&collation).unwrap();
        let Cow::Owned(SqlType::Varchar(Some(fitted), 3)) = value else {
            panic!("expected a fitted copy");
        };
        assert_eq!(fitted.bytes, b"ab ");
    }

    /// An unbounded `varchar(max)` has no limit to fit, so its plaintext is
    /// the whole encoded value: borrowed for ASCII, re-encoded otherwise.
    #[test]
    fn encrypted_unbounded_varchar_max_keeps_the_whole_value() {
        let collation = SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 52,
        };
        let max = |text: &str| {
            SqlType::VarcharMax(Some(SqlString::new(
                text.as_bytes().to_vec(),
                EncodingType::Utf8,
            )))
        };

        let parameter = RpcParameter::new(Some("@p".to_string()), StatusFlags::NONE, max("abcd"));
        let (value, had_loss) = parameter.value_for_encryption(&collation).unwrap();
        let Cow::Borrowed(SqlType::VarcharMax(Some(borrowed))) = value else {
            panic!("expected the value itself");
        };
        assert_eq!(borrowed.bytes, b"abcd");
        assert!(!had_loss);

        let parameter =
            RpcParameter::new(Some("@p".to_string()), StatusFlags::NONE, max("caf\u{e9}"));
        let (value, had_loss) = parameter.value_for_encryption(&collation).unwrap();
        let Cow::Owned(SqlType::VarcharMax(Some(encoded))) = value else {
            panic!("expected the cp1252 encoding");
        };
        assert_eq!(encoded.bytes, b"caf\xe9");
        assert!(!had_loss);
    }

    #[test]
    fn encrypted_preencoded_narrow_value_uses_fitted_prefix() {
        let collation = SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 52,
        };
        let parameter = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Varchar(
                Some(SqlString::new(
                    b"a ".to_vec(),
                    EncodingType::LcidBased(collation),
                )),
                1,
            ),
        );

        let (value, had_loss) = parameter.value_for_encryption(&collation).unwrap();
        let SqlType::Varchar(Some(value), 1) = value.as_ref() else {
            panic!("expected a fitted varchar(1)");
        };
        assert_eq!(value.bytes, b"a");
        assert!(!had_loss);
    }

    #[test]
    fn encrypted_non_narrow_value_stays_borrowed() {
        let collation = SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 52,
        };
        let parameter = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::VarBinaryMax(Some(vec![1; 8192])),
        );

        let (value, had_loss) = parameter.value_for_encryption(&collation).unwrap();

        assert!(matches!(value, Cow::Borrowed(_)));
        assert!(!had_loss);
    }

    #[test]
    fn explicit_limit_cannot_relax_rpc_declaration() {
        let collation = SqlCollation {
            info: 0,
            lcid_language_id: 0,
            col_flags: 0x40,
            sort_id: 0,
        };
        let parameter = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Varchar(Some(SqlString::from_utf8_string("ab".to_string())), 1),
        )
        .with_narrow_string_byte_limit(2);

        assert!(matches!(
            parameter.validate_before_send(&collation),
            Err(Error::EncodedValueTooLong {
                actual: 2,
                maximum: 1
            })
        ));

        let mut mock = MockNetworkWriter::new(256);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        assert!(matches!(
            block_on(parameter.serialize(&mut writer, &collation, false, &GenericEncoder::new())),
            Err(Error::EncodedValueTooLong {
                actual: 2,
                maximum: 1
            })
        ));
    }

    /// A UDT is declared by its own server-side name, not the TDS type name
    /// `udt`, which `sp_executesql` cannot resolve ("Cannot find data type
    /// udt", server error 2715). Only the parts the application supplied are
    /// emitted, matching msodbcsql's three branches at `sqlccmd.cpp:7485`.
    #[test]
    fn a_udt_is_declared_by_its_qualified_type_name() {
        let cases = [
            (None, None, "hierarchyid", "[hierarchyid]"),
            (None, Some("dbo"), "Point", "[dbo].[Point]"),
            (Some("mydb"), Some("dbo"), "Point", "[mydb].[dbo].[Point]"),
            // A catalog without a schema leaves the slot empty, which T-SQL
            // reads as the caller's default schema - the meaning of an omitted
            // part. msodbcsql produces the same text: its `%s.%s.%s` branch
            // quotes the absent schema to the empty string (`clntcomn.h:281`).
            (Some("mydb"), None, "Point", "[mydb]..[Point]"),
        ];
        for (db, schema, type_name, expected) in cases {
            let value = SqlType::Udt(
                UdtTypeName::new(
                    db.map(str::to_string),
                    schema.map(str::to_string),
                    type_name.to_string(),
                ),
                Some(vec![0x01]),
            );
            assert_eq!(
                RpcParameter::get_sql_name(&value, None).unwrap(),
                expected,
                "{db:?}.{schema:?}.{type_name}"
            );
        }
    }

    /// A `]` inside an identifier must be doubled or the quoting breaks out of
    /// the bracketed name.
    #[test]
    fn a_udt_declaration_escapes_a_closing_bracket() {
        let value = SqlType::Udt(
            UdtTypeName::new(None, None, "od]d".to_string()),
            Some(vec![0x01]),
        );
        assert_eq!(RpcParameter::get_sql_name(&value, None).unwrap(), "[od]]d]");
    }

    /// `write_b_varchar` encodes an empty part and an absent one identically,
    /// so the declaration must too - `Some(String::new())` declaring `[]`
    /// against a header that named nothing fails at the server.
    #[test]
    fn an_empty_udt_name_part_is_declared_as_absent() {
        let cases = [
            (Some(""), Some(""), "[Point]"),
            (Some(""), Some("dbo"), "[dbo].[Point]"),
            (Some("mydb"), Some(""), "[mydb]..[Point]"),
        ];
        for (db, schema, expected) in cases {
            let value = SqlType::Udt(
                UdtTypeName::new(
                    db.map(str::to_string),
                    schema.map(str::to_string),
                    "Point".to_string(),
                ),
                Some(vec![0x01]),
            );
            assert_eq!(
                RpcParameter::get_sql_name(&value, None).unwrap(),
                expected,
                "{db:?}.{schema:?}"
            );
        }
    }

    #[test]
    fn ordinary_parameters_do_not_inline_streaming_and_encryption_metadata() {
        let parameter = RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(42)));
        assert_eq!(
            std::mem::size_of_val(&parameter.streamed_declaration),
            size_of::<usize>()
        );
        assert_eq!(
            std::mem::size_of_val(&parameter.encrypted),
            size_of::<usize>()
        );
        assert!(std::mem::size_of_val(&parameter.numeric_declaration) <= 4);
        assert!(
            size_of::<RpcParameter>()
                <= size_of::<SqlType>() + size_of::<Option<String>>() + 6 * size_of::<usize>()
        );
    }

    /// Returns the RPC payload bytes written to the packet writer, stripping the
    /// 8-byte packet header.
    fn payload(writer: &PacketWriter) -> Vec<u8> {
        writer.get_payload().into_inner()[8..].to_vec()
    }

    /// Sample cipher metadata for encrypted-parameter serialization tests.
    fn sample_metadata() -> RpcEncryptionMetadata {
        RpcEncryptionMetadata {
            cipher_algorithm_id: 2,
            encryption_type: 1,
            database_id: 7,
            cek_id: 11,
            cek_version: 3,
            cek_md_version: [1, 2, 3, 4, 5, 6, 7, 8],
            normalization_rule_version: 1,
        }
    }

    /// The CryptoMetaData block bytes for [`sample_metadata`].
    fn sample_metadata_bytes() -> Vec<u8> {
        let mut b = vec![0x02, 0x01]; // cipher_algorithm_id, encryption_type
        b.extend_from_slice(&7i32.to_le_bytes()); // database_id
        b.extend_from_slice(&11i32.to_le_bytes()); // cek_id
        b.extend_from_slice(&3i32.to_le_bytes()); // cek_version
        b.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]); // cek_md_version
        b.push(0x01); // normalization_rule_version
        b
    }

    fn serialize_param(param: &RpcParameter) -> Vec<u8> {
        // Use a packet size large enough that even the PLP test stays within a
        // single packet, so the payload is contiguous (no interspersed headers).
        let mut mock = MockNetworkWriter::new(16384);
        let mut w = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation::default();
        let encoder = GenericEncoder {};
        block_on(param.serialize(&mut w, &collation, false, &encoder)).unwrap();
        payload(&w)
    }

    /// Serializes just the TYPE_INFO for a value (the plaintext base type info
    /// written before the CryptoMetaData of an encrypted parameter).
    fn type_info_bytes(value: &SqlType) -> Vec<u8> {
        let mut mock = MockNetworkWriter::new(16384);
        let mut w = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation::default();
        block_on(value.write_type_info(&mut w, &collation, None, None)).unwrap();
        payload(&w)
    }

    #[test]
    fn json_rpc_framing_preserves_the_following_parameter() {
        use crate::datatypes::sql_json::SqlJson;
        use crate::datatypes::tds_value_serializer::{PLP_NULL, PLP_TERMINATOR, PLP_UNKNOWN_LEN};

        for text in [Some(""), Some(" {\"n\":null,\"s\":\"\u{1f600}\"} "), None] {
            let mut mock = MockNetworkWriter::new(4096);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            let collation = SqlCollation::default();
            let value = SqlType::Json(text.map(|text| SqlJson::from(text.to_string())));
            let parameter = RpcParameter::new(None, StatusFlags::NONE, value);
            let next = RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(7)));
            block_on(parameter.serialize(&mut writer, &collation, true, &GenericEncoder::new()))
                .unwrap();
            block_on(next.serialize(&mut writer, &collation, true, &GenericEncoder::new()))
                .unwrap();

            let mut expected = vec![0, 0, 0xf4];
            match text {
                Some(text) => {
                    expected.extend_from_slice(&PLP_UNKNOWN_LEN.to_le_bytes());
                    if !text.is_empty() {
                        expected.extend_from_slice(&(text.len() as u32).to_le_bytes());
                        expected.extend_from_slice(text.as_bytes());
                    }
                    expected.extend_from_slice(&PLP_TERMINATOR.to_le_bytes());
                }
                None => expected.extend_from_slice(&PLP_NULL.to_le_bytes()),
            }
            expected.extend_from_slice(&[0, 0, 0x26, 4, 4, 7, 0, 0, 0]);
            assert_eq!(payload(&writer), expected, "{text:?}");
        }
    }

    #[test]
    fn legacy_lob_rpc_framing_preserves_the_following_parameter() {
        use crate::datatypes::sql_string::{EncodingType, SqlString};

        let collation = SqlCollation {
            info: 0x00000409,
            lcid_language_id: 0x0409,
            col_flags: 0,
            sort_id: 52,
        };
        let cases: Vec<(SqlType, u8, Option<Vec<u8>>)> = vec![
            (
                SqlType::Text(Some(SqlString::new(
                    "caf\u{e9}".as_bytes().to_vec(),
                    EncodingType::Utf8,
                ))),
                0x23,
                Some(b"caf\xe9".to_vec()),
            ),
            (
                SqlType::Text(Some(SqlString::new(
                    vec![0xe9, 0, b'x'],
                    EncodingType::DelayedSet,
                ))),
                0x23,
                Some(vec![0xe9, 0, b'x']),
            ),
            (
                SqlType::NText(Some(SqlString::new(
                    "A\u{1f600}".as_bytes().to_vec(),
                    EncodingType::Utf8,
                ))),
                0x63,
                Some(vec![b'A', 0, 0x3d, 0xd8, 0, 0xde]),
            ),
            (
                SqlType::NText(Some(SqlString::new(
                    vec![0xe9, b'a'],
                    EncodingType::LcidBased(collation),
                ))),
                0x63,
                Some(vec![0xe9, 0, b'a', 0]),
            ),
            (
                SqlType::Image(Some(vec![0, 0xff, 7])),
                0x22,
                Some(vec![0, 0xff, 7]),
            ),
            (
                SqlType::Text(Some(SqlString::from_utf8_string(String::new()))),
                0x23,
                Some(vec![]),
            ),
            (
                SqlType::NText(Some(SqlString::from_utf8_string(String::new()))),
                0x63,
                Some(vec![]),
            ),
            (SqlType::Image(Some(vec![])), 0x22, Some(vec![])),
            (SqlType::Text(None), 0x23, None),
            (SqlType::NText(None), 0x63, None),
            (SqlType::Image(None), 0x22, None),
        ];
        for (value, tds_type, data) in cases {
            let mut mock = MockNetworkWriter::new(4096);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            let parameter = RpcParameter::new(None, StatusFlags::NONE, value);
            let next = RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(7)));
            block_on(parameter.serialize(&mut writer, &collation, true, &GenericEncoder::new()))
                .unwrap();
            block_on(next.serialize(&mut writer, &collation, true, &GenericEncoder::new()))
                .unwrap();

            let length = u32::try_from(data.as_deref().map_or(0, <[u8]>::len)).unwrap();
            let mut expected = vec![0, 0, tds_type];
            expected.extend_from_slice(&length.to_le_bytes());
            if tds_type != 0x22 {
                expected.extend_from_slice(&[0x09, 0x04, 0, 0, 52]);
            }
            expected
                .extend_from_slice(&if data.is_some() { length } else { u32::MAX }.to_le_bytes());
            if let Some(data) = data {
                expected.extend_from_slice(&data);
            }
            expected.extend_from_slice(&[0, 0, 0x26, 4, 4, 7, 0, 0, 0]);
            assert_eq!(payload(&writer), expected, "{parameter:?}");
        }
    }

    #[test]
    fn streamed_legacy_declaration_keeps_a_max_wire_header() {
        for (wire_type, declaration, name, type_byte) in [
            (
                StreamedSqlType::VarcharMax,
                SqlType::Text(None),
                "text",
                0xa7,
            ),
            (
                StreamedSqlType::NVarcharMax,
                SqlType::NText(None),
                "ntext",
                0xe7,
            ),
            (
                StreamedSqlType::VarBinaryMax,
                SqlType::Image(None),
                "image",
                0xa5,
            ),
        ] {
            let parameter =
                RpcParameter::data_at_exec(Some("@p".into()), StatusFlags::NONE, wire_type)
                    .with_streamed_declaration(declaration);
            assert_eq!(parameter.sql_declaration().unwrap(), name);
            let bytes = serialize_param(&parameter);
            assert_eq!(&bytes[6..9], &[type_byte, 0xff, 0xff]);
            assert_eq!(bytes.len(), if type_byte == 0xa5 { 9 } else { 14 });
        }
    }

    /// A data-at-execution value collected before sending keeps the MAX/PLP
    /// framing it would have streamed with; only the declaration is legacy.
    #[test]
    fn materialized_legacy_declaration_keeps_plp_framing() {
        for (value, declaration, name, type_byte) in [
            (SqlType::VarcharMax(None), SqlType::Text(None), "text", 0xa7),
            (
                SqlType::NVarcharMax(None),
                SqlType::NText(None),
                "ntext",
                0xe7,
            ),
            (
                SqlType::VarBinaryMax(None),
                SqlType::Image(None),
                "image",
                0xa5,
            ),
        ] {
            let parameter = RpcParameter::new(Some("@p".into()), StatusFlags::NONE, value)
                .with_streamed_declaration(declaration);
            assert_eq!(parameter.sql_declaration().unwrap(), name);
            let bytes = serialize_param(&parameter);
            assert_eq!(&bytes[6..9], &[type_byte, 0xff, 0xff]);
            assert_eq!(&bytes[bytes.len() - 8..], &[0xff; 8], "PLP NULL");
        }
    }

    /// A short encrypted value is serialized as a BIGVARBINARY with the
    /// ENCRYPTED status flag, an inline length-prefixed value, and the trailing
    /// CryptoMetaData block.
    #[test]
    fn serialize_encrypted_short_value() {
        let mut param = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Int(Some(5)),
        );
        param.set_encrypted(Some(vec![0xAA, 0xBB, 0xCC, 0xDD]), sample_metadata(), false);

        let mut expected = vec![0x02, 0x40, 0x00, 0x70, 0x00]; // name: len 2, "@p" UTF-16LE
        expected.push(0x08); // status: ENCRYPTED
        expected.push(0xA5); // type: BIGVARBINARY
        expected.extend_from_slice(&8000u16.to_le_bytes()); // max length
        expected.extend_from_slice(&4u16.to_le_bytes()); // actual length
        expected.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // ciphertext
        expected.extend_from_slice(&type_info_bytes(&SqlType::Int(Some(5)))); // base TYPE_INFO
        expected.extend_from_slice(&sample_metadata_bytes());

        assert_eq!(serialize_param(&param), expected);
    }

    #[test]
    fn encrypted_conversion_loss_is_carried_by_the_rpc_message() {
        let mut param = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Varchar(
                Some(crate::datatypes::sql_string::SqlString::from_utf8_string(
                    "日".to_string(),
                )),
                1,
            ),
        );
        param.set_encrypted(Some(vec![0xAA]), sample_metadata(), true);

        let mut mock = MockNetworkWriter::new(256);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        block_on(param.serialize(
            &mut writer,
            &SqlCollation::default(),
            false,
            &GenericEncoder::new(),
        ))
        .unwrap();

        assert!(writer.code_page_conversion_loss());
    }

    /// An encrypted `bit` parameter writes its base TYPE_INFO as `BITN(1)`
    /// (0x68, 0x01), not the `INTN(1)` (0x26, 0x01 = tinyint) the normal RPC
    /// path uses. Always Encrypted does no implicit conversion, so an `INTN(1)`
    /// base type clashes with a `bit` column ("operand type clash").
    #[test]
    fn serialize_encrypted_bit_writes_bitn_base_type() {
        let mut param = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Bit(Some(true)),
        );
        param.set_encrypted(Some(vec![0xAA, 0xBB]), sample_metadata(), false);

        let mut expected = vec![0x02, 0x40, 0x00, 0x70, 0x00]; // name: len 2, "@p" UTF-16LE
        expected.push(0x08); // status: ENCRYPTED
        expected.push(0xA5); // type: BIGVARBINARY
        expected.extend_from_slice(&8000u16.to_le_bytes()); // max length
        expected.extend_from_slice(&2u16.to_le_bytes()); // actual length
        expected.extend_from_slice(&[0xAA, 0xBB]); // ciphertext
        expected.extend_from_slice(&[0x68, 0x01]); // base TYPE_INFO: BITN, length 1
        expected.extend_from_slice(&sample_metadata_bytes());

        assert_eq!(serialize_param(&param), expected);
    }

    /// An encrypted NULL value writes an actual length of -1 and no value bytes,
    /// still followed by the CryptoMetaData block.
    #[test]
    fn serialize_encrypted_null_value() {
        let mut param = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Int(None),
        );
        param.set_encrypted(None, sample_metadata(), false);

        let mut expected = vec![0x02, 0x40, 0x00, 0x70, 0x00];
        expected.push(0x08); // status: ENCRYPTED
        expected.push(0xA5); // type: BIGVARBINARY
        expected.extend_from_slice(&8000u16.to_le_bytes()); // max length
        expected.extend_from_slice(&(-1i16).to_le_bytes()); // NULL actual length
        expected.extend_from_slice(&type_info_bytes(&SqlType::Int(None))); // base TYPE_INFO
        expected.extend_from_slice(&sample_metadata_bytes());

        assert_eq!(serialize_param(&param), expected);
    }

    /// A value longer than 8000 bytes uses PLP chunked encoding: a PLP max-length
    /// sentinel, an 8-byte total length, a single length-prefixed chunk, and the
    /// PLP terminator, then the CryptoMetaData block.
    #[test]
    fn serialize_encrypted_plp_value() {
        let ciphertext = vec![0x55u8; 8001];
        let mut param = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::VarBinaryMax(None),
        );
        param.set_encrypted(Some(ciphertext.clone()), sample_metadata(), false);

        let mut expected = vec![0x02, 0x40, 0x00, 0x70, 0x00];
        expected.push(0x08); // status: ENCRYPTED
        expected.push(0xA5); // type: BIGVARBINARY
        expected.extend_from_slice(&0xFFFFu16.to_le_bytes()); // PLP max-length sentinel
        expected.extend_from_slice(&8001u64.to_le_bytes()); // total length
        expected.extend_from_slice(&8001u32.to_le_bytes()); // chunk length
        expected.extend_from_slice(&ciphertext); // chunk data
        expected.extend_from_slice(&0u32.to_le_bytes()); // PLP terminator
        expected.extend_from_slice(&type_info_bytes(&SqlType::VarBinaryMax(None))); // base TYPE_INFO
        expected.extend_from_slice(&sample_metadata_bytes());

        assert_eq!(serialize_param(&param), expected);
    }

    /// The ENCRYPTED status flag is forced on even when the parameter's options
    /// did not include it, preserving the BY_REF (output) flag.
    #[test]
    fn serialize_encrypted_preserves_output_flag() {
        let mut param = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::BY_REF_VALUE,
            SqlType::Int(Some(5)),
        );
        param.set_encrypted(Some(vec![0x01]), sample_metadata(), false);

        let bytes = serialize_param(&param);
        // Status byte follows the 5-byte name prefix.
        assert_eq!(
            bytes[5],
            StatusFlags::BY_REF_VALUE.bits() | StatusFlags::ENCRYPTED.bits()
        );
    }

    /// `EncryptedRpcValue` round-trips through `set_encrypted`.
    #[test]
    fn set_encrypted_stores_value() {
        let mut param = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Int(Some(5)),
        );
        param.set_encrypted(Some(vec![9, 9]), sample_metadata(), false);
        let stored: &EncryptedRpcValue = param.encrypted.as_ref().expect("encrypted set");
        assert_eq!(stored.ciphertext.as_deref(), Some(&[9u8, 9][..]));
        assert_eq!(stored.metadata.cek_id, 11);
    }

    #[test]
    fn test_get_sql_names() {
        let decimal =
            crate::datatypes::decoder::DecimalParts::from_i64(12345, 18, 5).expect("decimal parts");
        let cases: Vec<(SqlType, &str)> = vec![
            (SqlType::NVarchar(None, 50), "nvarchar(50)"),
            (SqlType::VarBinary(None, 100), "varbinary(100)"),
            (SqlType::Time(None), "time(7)"),
            (SqlType::DateTimeOffset(None), "datetimeoffset(7)"),
            (SqlType::DateTime2(None), "datetime2(7)"),
            (SqlType::NVarcharMax(None), "nvarchar(max)"),
            (SqlType::VarcharMax(None), "varchar(max)"),
            (SqlType::NVarchar(None, 4000), "nvarchar(4000)"),
            (SqlType::Varchar(None, 4000), "varchar(4000)"),
            (SqlType::VarBinary(None, 4000), "varbinary(4000)"),
            (SqlType::VarBinaryMax(None), "varbinary(max)"),
            (
                SqlType::Vector(
                    None,
                    3,
                    crate::datatypes::sqldatatypes::VectorBaseType::Float32,
                ),
                "vector(3)",
            ),
            // GH #45: SqlType::Numeric must not error when generating the RPC parameter
            // declaration. Covers both the value-present and value-absent paths.
            (SqlType::Numeric(Some(decimal)), "numeric(18,5)"),
            (SqlType::Numeric(None), "numeric(18,10)"),
            // Sibling fix: SqlType::Char / SqlType::NChar must produce `char(N)` / `nchar(N)`.
            (SqlType::Char(None, 10), "char(10)"),
            (SqlType::NChar(None, 25), "nchar(25)"),
            // sql_variant declares as `sql_variant` with no length suffix.
            (
                SqlType::Variant(Box::new(SqlType::Int(Some(1)))),
                "sql_variant",
            ),
        ];
        for (sql_type, expected) in cases {
            let rpc_param = RpcParameter::get_sql_name(&sql_type, None)
                .unwrap_or_else(|e| panic!("get_sql_name failed for {sql_type:?}: {e}"));
            assert_eq!(rpc_param, expected, "case: {sql_type:?}");
        }
    }

    /// Without a separate SQL target, supplied metadata drives both declaration
    /// and wire type, including when the value is NULL.
    #[test]
    fn type_metadata_drives_declaration_and_wire_metadata() {
        let param = RpcParameter::new(
            Some("@P1".to_string()),
            StatusFlags::NONE,
            SqlType::Decimal(None),
        )
        .with_type_metadata(RpcTypeMetadata {
            precision: Some(12),
            scale: Some(3),
        });

        let mut declarations = String::new();
        build_parameter_list_string(&vec![param.clone()], &mut declarations).unwrap();
        assert_eq!(declarations, "@P1 decimal(12,3)");

        // Layout: name (len 3, "@P1" UTF-16LE), status, then TYPE_INFO
        // `NUMERICN, max_len, precision, scale`.
        let bytes = serialize_param(&param);
        let type_info = &bytes[1 + 3 * 2 + 1..];
        assert_eq!(
            type_info[0],
            crate::datatypes::sqldatatypes::TdsDataType::NumericN as u8
        );
        assert_eq!(
            (type_info[2], type_info[3]),
            (12, 3),
            "wire precision/scale must match the declaration"
        );
    }

    #[test]
    fn numeric_declaration_does_not_change_wire_value_metadata() {
        use crate::datatypes::decoder::DecimalParts;

        for value in [
            SqlType::Numeric(Some(DecimalParts::new(true, 8, 2, 12345))),
            SqlType::Decimal(Some(DecimalParts::new(true, 8, 2, 12345))),
            SqlType::Numeric(None),
            SqlType::Decimal(None),
        ] {
            let type_name = if matches!(value, SqlType::Numeric(_)) {
                "numeric"
            } else {
                "decimal"
            };
            let parameter = RpcParameter::new(Some("@P1".into()), StatusFlags::NONE, value)
                .with_type_metadata(RpcTypeMetadata {
                    precision: Some(8),
                    scale: Some(2),
                });
            let wire = serialize_param(&parameter);
            assert_eq!(
                parameter.sql_declaration().unwrap(),
                format!("{type_name}(8,2)")
            );
            let parameter = parameter.with_numeric_declaration(12, 4).unwrap();
            let mut declaration = String::new();
            build_parameter_list_string(&vec![parameter.clone()], &mut declaration).unwrap();
            assert_eq!(declaration, format!("@P1 {type_name}(12,4)"));
            assert_eq!(serialize_param(&parameter), wire);
            let deferred = parameter.into_deferred_data_at_exec().unwrap();
            assert_eq!(
                deferred.sql_declaration().unwrap(),
                format!("{type_name}(12,4)")
            );
        }
    }

    #[test]
    fn deferred_vector_template_requires_float16_support_and_cannot_be_sent_as_a_value() {
        use crate::datatypes::sqldatatypes::VectorBaseType;

        let param = RpcParameter::new(
            Some("@v".into()),
            StatusFlags::NONE,
            SqlType::Vector(None, 3, VectorBaseType::Float16),
        )
        .into_deferred_data_at_exec()
        .unwrap();
        assert!(matches!(
            param.ensure_vector_version_supported(1),
            Err(Error::VectorVersionUnsupported {
                version: 1,
                operation: crate::error::VectorOperation::Parameters
            })
        ));
        param.ensure_vector_version_supported(2).unwrap();
        let mut mock = MockNetworkWriter::new(4096);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        assert!(matches!(
            block_on(param.serialize(
                &mut writer,
                &SqlCollation::default(),
                true,
                &GenericEncoder::new()
            )),
            Err(Error::UsageError(_))
        ));
        assert!(matches!(
            param.into_deferred_data_at_exec(),
            Err(Error::UsageError(_))
        ));
    }

    #[test]
    fn numeric_declaration_validates_type_precision_and_scale() {
        for (precision, scale) in [(0, 0), (39, 0), (8, 9)] {
            assert!(
                RpcParameter::new(None, StatusFlags::NONE, SqlType::Numeric(None))
                    .with_numeric_declaration(precision, scale)
                    .is_err()
            );
        }
        for (precision, scale) in [(1, 0), (1, 1), (38, 0), (38, 38)] {
            assert!(
                RpcParameter::new(None, StatusFlags::NONE, SqlType::Numeric(None))
                    .with_numeric_declaration(precision, scale)
                    .is_ok()
            );
        }
        assert!(
            RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(42)))
                .with_numeric_declaration(12, 2)
                .is_err()
        );
        assert!(
            RpcParameter::data_at_exec(None, StatusFlags::NONE, StreamedSqlType::VarcharMax)
                .with_numeric_declaration(12, 2)
                .is_err()
        );
    }

    /// A typed NULL `time`/`datetime2`/`datetimeoffset` has no value to read a
    /// scale from, so the metadata must drive the declaration.
    #[test]
    fn type_metadata_supplies_temporal_scale() {
        let cases = [
            (SqlType::Time(None), "time(4)"),
            (SqlType::DateTime2(None), "datetime2(4)"),
            (SqlType::DateTimeOffset(None), "datetimeoffset(4)"),
        ];
        let metadata = RpcTypeMetadata {
            precision: None,
            scale: Some(4),
        };
        for (sql_type, expected) in cases {
            assert_eq!(
                RpcParameter::get_sql_name(&sql_type, Some(metadata)).unwrap(),
                expected,
                "case: {sql_type:?}"
            );
        }
    }

    /// `vector(N)` implies float32; a float16 vector must say so explicitly.
    #[test]
    fn vector_declaration_spells_out_float16() {
        use crate::datatypes::sqldatatypes::VectorBaseType;
        assert_eq!(
            RpcParameter::get_sql_name(&SqlType::Vector(None, 3, VectorBaseType::Float32), None)
                .unwrap(),
            "vector(3)"
        );
        assert_eq!(
            RpcParameter::get_sql_name(&SqlType::Vector(None, 3, VectorBaseType::Float16), None)
                .unwrap(),
            "vector(3, float16)"
        );
    }

    /// `get_sql_name` must surface `Error::ImplementationError` when the underlying
    /// `TdsDataType` has no SQL declaration name, rather than panicking. There is no
    /// `SqlType` that currently routes to such a variant, so this is exercised by
    /// constructing the `TdsDataType` directly.
    #[test]
    fn test_get_sql_name_propagates_implementation_error() {
        use crate::datatypes::sqldatatypes::TdsDataType;
        let err = TdsDataType::IntN.get_meta_type_name().expect_err(
            "TdsDataType::IntN should have no SQL declaration name; \
             update test if you added a mapping.",
        );
        assert!(matches!(err, Error::ImplementationError(_)));
    }

    /// Table-valued parameters are declared by their schema-qualified table type
    /// name with the mandatory `READONLY` suffix; an absent schema stays unqualified.
    #[test]
    fn test_get_sql_name_tvp() {
        use crate::datatypes::sql_tvp::TvpTypeName;

        let schema_qualified = SqlType::Table(
            TvpTypeName::new(Some("sales".to_string()), "OrderList".to_string()),
            None,
        );
        assert_eq!(
            RpcParameter::get_sql_name(&schema_qualified, None).unwrap(),
            "[sales].[OrderList] READONLY"
        );

        let default_schema = SqlType::Table(TvpTypeName::new(None, "OrderList".to_string()), None);
        assert_eq!(
            RpcParameter::get_sql_name(&default_schema, None).unwrap(),
            "[OrderList] READONLY"
        );
    }

    #[test]
    fn test_get_sql_name_tvp_escapes_closing_brackets() {
        use crate::datatypes::sql_tvp::TvpTypeName;

        let name = SqlType::Table(
            TvpTypeName::new(Some("sales]x".to_string()), "Order]List".to_string()),
            None,
        );
        assert_eq!(
            RpcParameter::get_sql_name(&name, None).unwrap(),
            "[sales]]x].[Order]]List] READONLY"
        );
    }

    /// A `SqlType::Table` maps to the `SqlTable` TDS wire type.
    #[test]
    fn test_tds_data_type_from_table() {
        use crate::datatypes::sql_tvp::TvpTypeName;
        use crate::datatypes::sqldatatypes::TdsDataType;

        let value = SqlType::Table(TvpTypeName::new(None, "OrderList".to_string()), None);
        assert_eq!(TdsDataType::from(&value), TdsDataType::SqlTable);
    }

    /// `value()` returns a reference to the parameter's plaintext value, which
    /// the parameter-encryption path uses before encrypting.
    #[test]
    fn value_returns_plaintext() {
        let param = RpcParameter::new(
            Some("@p".to_string()),
            StatusFlags::NONE,
            SqlType::Int(Some(42)),
        );
        assert_eq!(param.value().unwrap(), &SqlType::Int(Some(42)));
    }

    /// Serializes a data-at-execution PLP parameter via the normal `serialize`
    /// path (which, for a `data_at_exec` param, writes only the header and opens
    /// the value), returning the payload bytes.
    fn streamed_header_bytes(param: &RpcParameter, is_positional: bool) -> Vec<u8> {
        let mut mock = MockNetworkWriter::new(16384);
        let mut w = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation::default();
        let encoder = GenericEncoder {};
        block_on(param.serialize(&mut w, &collation, is_positional, &encoder)).unwrap();
        payload(&w)
    }

    fn serialize_named(name: &str) -> TdsResult<Vec<u8>> {
        let param = RpcParameter::new(
            Some(name.to_string()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        );
        let mut mock = MockNetworkWriter::new(16384);
        let mut w = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        block_on(param.serialize(&mut w, &SqlCollation::default(), false, &GenericEncoder {}))?;
        Ok(payload(&w))
    }

    fn validate_named(name: &str) -> TdsResult<()> {
        RpcParameter::new(
            Some(name.to_string()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        )
        .validate_named_before_send(&SqlCollation::default())
    }

    /// [MS-TDS] 2.2.5.2.2: a B_VARCHAR count is in UTF-16 units, not UTF-8
    /// bytes. `@é` is 2 units (3 UTF-8 bytes); `@😀` is 3 units, the emoji
    /// a surrogate pair (5 UTF-8 bytes).
    #[test]
    fn named_parameter_name_count_is_utf16_units() {
        let cases: [(&str, &[u8]); 3] = [
            ("@p", &[0x02, 0x40, 0x00, 0x70, 0x00]),
            ("@é", &[0x02, 0x40, 0x00, 0xE9, 0x00]),
            ("@😀", &[0x03, 0x40, 0x00, 0x3D, 0xD8, 0x00, 0xDE]),
        ];
        for (name, expected_name) in cases {
            let bytes = serialize_named(name).unwrap();
            assert_eq!(&bytes[..expected_name.len()], expected_name, "{name}");
            // Status flags, then INTN(4) TYPE_INFO and value 1.
            assert_eq!(
                &bytes[expected_name.len()..],
                &[0x00, 0x26, 0x04, 0x04, 0x01, 0x00, 0x00, 0x00],
                "{name}"
            );
        }
    }

    /// 128 UTF-16 units is the longest name, whatever the UTF-8 length; 129,
    /// and the counts 0xFE/0xFF that would read as NoExecFlag/BatchFlag, are
    /// rejected by both preflight and serialize, before any byte is written.
    #[test]
    fn named_parameter_name_bound_is_128_utf16_units() {
        let bmp_max = format!("@{}", "名".repeat(127));
        let supplementary_max = format!("@a{}", "😀".repeat(63));
        for name in [&bmp_max, &supplementary_max] {
            assert_eq!(name.encode_utf16().count(), 128);
            validate_named(name).unwrap();
            let bytes = serialize_named(name).unwrap();
            assert_eq!(bytes[0], 0x80);
            assert_eq!(bytes.len(), 1 + 128 * 2 + 8);
        }
        assert!(bmp_max.len() > 255);

        let rejected = [
            (format!("@{}", "名".repeat(128)), 129),
            (format!("@{}", "😀".repeat(64)), 129),
            (format!("@{}", "n".repeat(253)), 0xFE),
            (format!("@{}", "n".repeat(254)), 0xFF),
            (format!("@{}", "é".repeat(255)), 256),
        ];
        for (name, units) in &rejected {
            assert_eq!(name.encode_utf16().count(), *units);
            for result in [validate_named(name), serialize_named(name).map(|_| ())] {
                assert!(
                    matches!(&result, Err(Error::UsageError(m)) if m.contains("too long")),
                    "{result:?}"
                );
            }
        }
    }

    /// A positional parameter never writes its name, so an overlong one is
    /// neither validated nor emitted.
    #[test]
    fn positional_parameter_ignores_overlong_name() {
        let param = RpcParameter::new(
            Some(format!("@{}", "é".repeat(300))),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        );
        param
            .validate_before_send(&SqlCollation::default())
            .unwrap();
        let mut mock = MockNetworkWriter::new(16384);
        let mut w = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        block_on(param.serialize(&mut w, &SqlCollation::default(), true, &GenericEncoder {}))
            .unwrap();
        assert_eq!(
            payload(&w),
            [0x00, 0x00, 0x26, 0x04, 0x04, 0x01, 0x00, 0x00, 0x00]
        );
    }

    /// A named data-at-execution `nvarchar(max)` param serializes to just the
    /// header: name prefix, status-flags byte, then the value's TYPE_INFO. The
    /// PLP length field (opener or NULL), value bytes and terminator are all
    /// written later by the streaming driver, not here.
    #[test]
    fn serialize_data_at_exec_named() {
        let param = RpcParameter::data_at_exec(
            Some("@p".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::NVarcharMax,
        );

        let mut expected = vec![0x02, 0x40, 0x00, 0x70, 0x00]; // name: len 2, "@p" UTF-16LE
        expected.push(StatusFlags::NONE.bits()); // status flags
        expected.extend_from_slice(&type_info_bytes(&SqlType::NVarcharMax(None))); // TYPE_INFO

        assert_eq!(streamed_header_bytes(&param, false), expected);
    }

    /// A named data-at-execution `varchar(max)` param serializes with the same
    /// header shape as the other MAX types, using the varchar TYPE_INFO. Covers
    /// the third streamable type (nvarchar/varchar/varbinary all supported).
    #[test]
    fn serialize_data_at_exec_varchar_max_named() {
        let param = RpcParameter::data_at_exec(
            Some("@p".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::VarcharMax,
        );

        let mut expected = vec![0x02, 0x40, 0x00, 0x70, 0x00]; // name: len 2, "@p" UTF-16LE
        expected.push(StatusFlags::NONE.bits()); // status flags
        expected.extend_from_slice(&type_info_bytes(&SqlType::VarcharMax(None))); // TYPE_INFO

        assert_eq!(streamed_header_bytes(&param, false), expected);
    }

    /// A positional data-at-execution param writes a zero-length name byte in
    /// place of the name, then the same status/TYPE_INFO header (no length field).
    #[test]
    fn serialize_data_at_exec_positional() {
        let param =
            RpcParameter::data_at_exec(None, StatusFlags::NONE, StreamedSqlType::VarBinaryMax);

        let mut expected = vec![0x00]; // zero-length name (positional)
        expected.push(StatusFlags::NONE.bits());
        expected.extend_from_slice(&type_info_bytes(&SqlType::VarBinaryMax(None)));

        assert_eq!(streamed_header_bytes(&param, true), expected);
    }

    #[test]
    fn serialize_data_at_exec_xml_named() {
        let param = RpcParameter::data_at_exec(
            Some("@p".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::Xml,
        );

        let mut expected = vec![0x02, 0x40, 0x00, 0x70, 0x00];
        expected.push(StatusFlags::NONE.bits());
        expected.extend_from_slice(&type_info_bytes(&SqlType::Xml(None)));

        assert_eq!(streamed_header_bytes(&param, false), expected);
    }

    #[test]
    fn serialize_data_at_exec_udt_includes_type_name() {
        let type_name = UdtTypeName::new(None, Some("dbo".to_string()), "Point".to_string());
        let param = RpcParameter::data_at_exec(
            Some("@p".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::Udt(type_name.clone()),
        );

        let mut expected = vec![0x02, 0x40, 0x00, 0x70, 0x00];
        expected.push(StatusFlags::NONE.bits());
        expected.extend_from_slice(&type_info_bytes(&SqlType::Udt(type_name, None)));

        assert_eq!(streamed_header_bytes(&param, false), expected);
    }

    #[test]
    fn serialize_empty_json_preserves_following_parameter_framing() {
        let parameters = [
            RpcParameter::new(
                None,
                StatusFlags::NONE,
                SqlType::Json(Some(String::new().into())),
            ),
            RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(42))),
        ];
        let mut mock = MockNetworkWriter::new(256);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        for parameter in &parameters {
            block_on(parameter.serialize(
                &mut writer,
                &SqlCollation::default(),
                true,
                &GenericEncoder {},
            ))
            .unwrap();
        }
        let mut expected = vec![0, 0, 0xf4];
        expected.extend_from_slice(&PLP_UNKNOWN_LEN.to_le_bytes());
        expected.extend_from_slice(&0u32.to_le_bytes());
        expected.extend_from_slice(&[0, 0, 0x26, 4, 4, 42, 0, 0, 0]);
        assert_eq!(payload(&writer), expected);
    }

    #[test]
    fn serialize_data_at_exec_json_has_no_collation_or_schema() {
        let param = RpcParameter::data_at_exec(
            Some("@p".to_string()),
            StatusFlags::BY_REF_VALUE,
            StreamedSqlType::Json,
        );
        assert_eq!(
            streamed_header_bytes(&param, false),
            vec![2, 0x40, 0, 0x70, 0, 1, 0xf4]
        );
    }

    /// Every streamed type declares itself in the `sp_executesql` `@params`
    /// string under its own T-SQL name, so the server binds the same type it
    /// sees in TYPE_INFO.
    #[test]
    fn streamed_params_declare_their_sql_type_name() {
        let cases = [
            (StreamedSqlType::NVarcharMax, "nvarchar(max)"),
            (StreamedSqlType::VarcharMax, "varchar(max)"),
            (StreamedSqlType::VarBinaryMax, "varbinary(max)"),
            (StreamedSqlType::Xml, "xml"),
            (StreamedSqlType::Json, "json"),
            (
                StreamedSqlType::Udt(UdtTypeName::new(
                    None,
                    Some("dbo".to_string()),
                    "Point".to_string(),
                )),
                "[dbo].[Point]",
            ),
        ];

        for (streamed, expected_name) in cases {
            let params = vec![RpcParameter::data_at_exec(
                Some("@p".to_string()),
                StatusFlags::NONE,
                streamed.clone(),
            )];
            let mut list = String::new();
            build_parameter_list_string(&params, &mut list).unwrap();
            assert_eq!(list, format!("@p {expected_name}"), "for {streamed:?}");
        }
    }

    /// The constructor only accepts streamable wire types.
    #[test]
    fn data_at_exec_constructor_requires_streamed_sql_type() {
        let param = RpcParameter::data_at_exec(
            Some("@p".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::VarBinaryMax,
        );
        assert!(param.is_data_at_exec());
    }

    /// Encrypted parameters cannot be streamed incrementally.
    #[test]
    fn serialize_data_at_exec_rejects_encrypted() {
        let mut param = RpcParameter::data_at_exec(
            Some("@p".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::VarBinaryMax,
        );
        param.set_encrypted(Some(vec![0x01, 0x02]), sample_metadata(), false);

        let mut mock = MockNetworkWriter::new(16384);
        let mut w = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let collation = SqlCollation::default();
        let encoder = GenericEncoder {};
        let err = block_on(param.serialize(&mut w, &collation, false, &encoder))
            .expect_err("encrypted parameter must be rejected");
        assert!(matches!(err, Error::UsageError(_)));
    }

    /// `value()` on a streamed parameter must return a usage error, not panic:
    /// it is reachable from safe code (e.g. parameter-encryption / describe
    /// paths) whenever a caller bypasses [`RpcParameter::reject_data_at_exec`].
    #[test]
    fn value_on_streamed_param_returns_usage_error() {
        let param = RpcParameter::data_at_exec(
            Some("@p".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::VarBinaryMax,
        );
        assert!(matches!(param.value(), Err(Error::UsageError(_))));
    }

    /// `reject_data_at_exec` is the shared guard every non-streaming entry
    /// point uses to reject a streamed parameter before it can reach
    /// [`RpcParameter::value`] or an incomplete serialization.
    #[test]
    fn reject_data_at_exec_rejects_only_streamed_params() {
        let materialized = RpcParameter::new(
            Some("@id".to_string()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        );
        assert!(RpcParameter::reject_data_at_exec([&materialized]).is_ok());

        let streamed = RpcParameter::data_at_exec(
            Some("@v".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::VarBinaryMax,
        );
        let err = RpcParameter::reject_data_at_exec([&materialized, &streamed])
            .expect_err("a streamed parameter in the list must be rejected");
        assert!(matches!(err, Error::UsageError(_)));
    }

    /// msodbcsql's format (`CRPCSQLSender::SendParamList`): `,` between
    /// entries, ` OUTPUT` for by-reference values, no trailing space. Type
    /// names, including UDT, TVP and streamed ones, are unchanged.
    #[test]
    fn declaration_uses_msodbcsql_separators() {
        use crate::datatypes::sql_tvp::TvpTypeName;

        let params = vec![
            RpcParameter::new(
                Some("@P1".to_string()),
                StatusFlags::NONE,
                SqlType::Int(Some(1)),
            ),
            RpcParameter::new(
                Some("@P2".to_string()),
                StatusFlags::BY_REF_VALUE,
                SqlType::NVarchar(None, 40),
            ),
            RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(2))),
            RpcParameter::new(
                Some("@P3".to_string()),
                StatusFlags::NONE,
                SqlType::Udt(
                    UdtTypeName::new(None, Some("dbo".to_string()), "Point".to_string()),
                    None,
                ),
            ),
            RpcParameter::new(
                Some("@P4".to_string()),
                StatusFlags::NONE,
                SqlType::Table(
                    TvpTypeName::new(Some("dbo".to_string()), "IntList".to_string()),
                    None,
                ),
            ),
            RpcParameter::data_at_exec(
                Some("@P5".to_string()),
                StatusFlags::BY_REF_VALUE,
                StreamedSqlType::VarBinaryMax,
            ),
            RpcParameter::new(
                Some("@P6".to_string()),
                StatusFlags::NONE,
                SqlType::NVarcharMax(None),
            ),
        ];
        let mut declaration = String::new();
        build_parameter_list_string(&params, &mut declaration).unwrap();
        assert_eq!(
            declaration,
            "@P1 int,@P2 nvarchar(40) OUTPUT,@P3 [dbo].[Point],@P4 [dbo].[IntList] READONLY,\
             @P5 varbinary(max) OUTPUT,@P6 nvarchar(max)"
        );

        let mut empty = String::new();
        build_parameter_list_string(&Vec::<RpcParameter>::new(), &mut empty).unwrap();
        assert_eq!(empty, "");
    }
}
