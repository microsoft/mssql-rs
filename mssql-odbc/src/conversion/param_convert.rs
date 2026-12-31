// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Conversion from a bound application parameter buffer (`BoundParam`) to a
//! TDS RPC parameter (`RpcParameter`).
//!
//! Which C/SQL pairings reach this module is decided at bind time by
//! [`crate::api::type_rules`] and [`crate::params::conversion_matrix`];
//! `SQL_C_DEFAULT` has already been resolved to a concrete C type by then.
//! A data-at-execution parameter is declared from its SQL type, not its C
//! type: a PLP-able target streams, and anything else is collected and
//! converted whole through the ordinary materializing path -- see
//! [`dae_plan`]. A wideness mismatch (`SQL_C_WCHAR` streamed against a narrow
//! SQL type, or the reverse) is transcoded chunk by chunk, carrying a
//! character split across two `SQLPutData` calls -- see [`DaeTranscode`].
//! `SQL_DEFAULT_PARAM` is rejected with `07S01`, and an invalid negative
//! `StrLen_or_Ind` with `HY090`.
//!
//! A `SQL_NULL_DATA` parameter is materialised as a typed TDS NULL from
//! `sql_type` -- see [`typed_null`].

use std::borrow::Cow;

use mssql_tds::datatypes::column_values::{
    SqlDate, SqlDateTime2, SqlDateTimeOffset, SqlTime, SqlXml,
};
use mssql_tds::datatypes::decoder::DecimalParts;
use mssql_tds::datatypes::sql_json::SqlJson;
use mssql_tds::datatypes::sql_string::{EncodingType, SqlString, encode_narrow};
use mssql_tds::datatypes::sql_tvp::{TvpColumnDef, TvpTableData, TvpTypeName};
use mssql_tds::datatypes::sql_udt::UdtTypeName;
use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
use mssql_tds::datatypes::sqltypes::SqlType;
use mssql_tds::message::parameters::rpc_parameters::{
    ParameterName, RpcParameter, RpcTypeMetadata, StatusFlags, StreamedSqlType,
};
use mssql_tds::token::tokens::SqlCollation;
use uuid::Uuid;

use crate::api::odbc_types::{
    SQL_BIGINT, SQL_BINARY, SQL_BIT, SQL_C_BINARY, SQL_C_CHAR, SQL_C_LONG, SQL_C_NUMERIC,
    SQL_C_SBIGINT, SQL_C_SHORT, SQL_C_SLONG, SQL_C_SS_VECTOR, SQL_C_SSHORT, SQL_C_TINYINT,
    SQL_C_UTINYINT, SQL_C_WCHAR, SQL_CHAR, SQL_DATA_AT_EXEC, SQL_DECIMAL, SQL_DEFAULT_PARAM,
    SQL_DOUBLE, SQL_FLOAT, SQL_GUID, SQL_INTEGER, SQL_LEN_DATA_AT_EXEC_OFFSET, SQL_LONGVARBINARY,
    SQL_LONGVARCHAR, SQL_NULL_DATA, SQL_NUMERIC, SQL_REAL, SQL_SMALLINT, SQL_SS_JSON, SQL_SS_TIME2,
    SQL_SS_TIMESTAMPOFFSET, SQL_SS_UDT, SQL_SS_VARIANT, SQL_SS_VECTOR, SQL_SS_VECTOR_ELEMENT_SIZE,
    SQL_SS_XML, SQL_TINYINT, SQL_TYPE_DATE, SQL_TYPE_TIME, SQL_TYPE_TIMESTAMP, SQL_VARBINARY,
    SQL_VARCHAR, SQL_WCHAR, SQL_WLONGVARCHAR, SQL_WVARCHAR, SqlGuid, SqlLen, SqlNumericStruct,
    SqlSmallInt, SqlSsVectorLayout, SqlULen,
};
use crate::api::sqlstate::{
    DiagMsg, ERR_DATA_AT_EXEC_NOT_STAGED, ERR_DATETIME_FIELD_OVERFLOW, ERR_INTERNAL_CONVERSION,
    ERR_INVALID_ATTRIBUTE_VALUE, ERR_INVALID_CHARACTER_VALUE, ERR_INVALID_DATETIME_FORMAT,
    ERR_INVALID_NULL_POINTER, ERR_INVALID_PARAM_PRECISION_OR_SCALE,
    ERR_INVALID_STRING_OR_BUFFER_LENGTH, ERR_INVALID_USE_OF_DEFAULT_PARAM, ERR_MEMORY_ALLOCATION,
    ERR_MISSING_TVP_TYPE_NAME, ERR_MISSING_UDT_TYPE_NAME, ERR_NUMERIC_OUT_OF_RANGE,
    ERR_OPTIONAL_FEATURE_NOT_IMPLEMENTED, ERR_PARAM_C_TYPE_NOT_IMPLEMENTED,
    ERR_PARAM_CONVERSION_NOT_IMPLEMENTED, ERR_PARAM_SQL_TYPE_NOT_IMPLEMENTED,
    ERR_PARAM_STRING_TRUNCATION, ERR_RESTRICTED_DATA_TYPE, ERR_UNBOUND_PARAMETER,
};
use crate::api::type_rules::{
    SQL_PREC_BIGCHARBINARY, SQL_PREC_NCHAR, SQL_PREC_NTEXT, SQL_PREC_NUMERIC, SQL_PREC_TEXTIMAGE,
    SQL_PREC_UDT, SQL_PREC_UNLIMITED, is_wide_character_sql_type,
};
use crate::conversion::client_encoding::ClientEncoding;
use crate::conversion::datetime::{
    DateTimeParts, MAX_DAYS_SINCE_0001, TICKS_PER_DAY, civil_from_days_since_0001,
    days_since_0001_from_civil, is_valid_timezone_offset, parse_datetime_literal,
};
use crate::conversion::error::{ConvError, ConvOk};
use crate::conversion::numeric::{
    NumericSource, UnderflowPolicy, narrow_f64_to_f32, narrow_i128, parse_numeric_text,
    parse_numeric_text_with_policy,
};
use crate::conversion::param_buffer::{AppValue, Indicator, read_indicator, read_param_value};
use crate::handles::desc::UdtNames;
use crate::params::{
    BoundParam, ParamArrayLayoutError, conversion_matrix::is_supported_conversion,
};

/// Why a bound parameter could not be turned into an RPC parameter.
///
/// Each variant carries its own SQLSTATE through [`diag`]. All but [`Value`]
/// describe the binding rather than the data; [`Value`] wraps a
/// [`crate::conversion::error::ConvError`] from the shared value model.
///
/// [`diag`]: ParamBuildError::diag
/// [`Value`]: ParamBuildError::Value
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParamBuildError {
    /// Backstop only: bind time rejects any C type the conversion matrix does
    /// not list, so reaching this means the matrix and this module disagree.
    UnsupportedCType(SqlSmallInt),
    /// Backstop only: data-at-execution is supported, but `SQLExecute` and
    /// `SQLExecDirect` stage those parameters as streaming placeholders before
    /// reaching this module. An indicator that survives to here means staging
    /// missed the parameter, so the value buffer holds the application's token
    /// rather than data. Reported as a driver error, not "not implemented".
    DataAtExecNotStaged,
    /// `StrLen_or_Ind` was `SQL_DEFAULT_PARAM` on a statement that is not a
    /// canonical procedure call.
    InvalidUseOfDefaultParam,
    /// `StrLen_or_Ind` is a negative value that is not a valid input length.
    InvalidLength(SqlLen),
    /// The parameter carries a value but `ParameterValuePtr` is null.
    NullValuePointer,
    /// A null `ParameterValuePtr` paired with a length that is not zero, or
    /// with a fixed-width C type. msodbcsql answers `HY090` here.
    InvalidBufferLength,
    /// Character data longer than the declared length, in more than trailing
    /// blanks.
    StringTruncation,
    /// Temporary storage for a data-at-execution chunk could not be reserved.
    MemoryAllocation,
    /// A date/time C struct that names no real instant.
    InvalidDateTime,
    /// A date/time component the declared target cannot carry, and it was not
    /// zero - a time on a `date`, or a fraction past the declared scale.
    DateTimeFieldOverflow,
    /// `ColumnSize` cannot be expressed as a T-SQL declaration for `SqlType`.
    InvalidParameterSize(usize),
    /// `DecimalDigits` cannot be expressed as a T-SQL scale for `SqlType`.
    InvalidDecimalDigits(SqlSmallInt),
    /// The SQL type cannot be materialised as a typed NULL.
    UnsupportedSqlType(SqlSmallInt),
    /// Backstop only: the C and SQL families are both known but the pairing
    /// between them is not built yet, so the matrix and this module disagree.
    ConversionNotImplemented,
    /// A `SQL_SS_UDT` parameter with no `SQL_CA_SS_UDT_TYPE_NAME` on its IPD
    /// record. The server cannot resolve the type without it.
    MissingUdtTypeName,
    /// A `SQL_SS_TABLE` parameter with no table type name on its IPD record.
    /// The server cannot resolve the table type without it.
    MissingTableTypeName,
    /// A TVP row count is negative (other than SQL_DEFAULT_PARAM) or exceeds
    /// the bound row capacity.
    InvalidTvpRowCount,
    /// The materialized TVP path encountered a DAE column without a
    /// table-level DAE sequence.
    TvpColumnDataAtExec(usize),
    /// A TVP cell could not be converted. The coordinates are zero-based.
    TvpCellConversion {
        row: usize,
        column: usize,
        diagnostic: DiagMsg,
    },
    /// A table-valued parameter has rows but one of its constituent columns
    /// (0-based index) was never bound under `SQL_SOPT_SS_PARAM_FOCUS`.
    TvpColumnUnbound(usize),
    /// The value could not be represented in the target SQL type.
    Value(ConvError),
    Vector(crate::conversion::vector::VectorError),
}

impl ParamBuildError {
    pub(crate) fn diag(self) -> DiagMsg {
        match self {
            Self::UnsupportedCType(_) => ERR_PARAM_C_TYPE_NOT_IMPLEMENTED,
            Self::DataAtExecNotStaged => ERR_DATA_AT_EXEC_NOT_STAGED,
            Self::InvalidUseOfDefaultParam => ERR_INVALID_USE_OF_DEFAULT_PARAM,
            Self::InvalidLength(_) => ERR_INVALID_STRING_OR_BUFFER_LENGTH,
            Self::NullValuePointer => ERR_INVALID_NULL_POINTER,
            Self::InvalidBufferLength => ERR_INVALID_STRING_OR_BUFFER_LENGTH,
            Self::StringTruncation => ERR_PARAM_STRING_TRUNCATION,
            Self::MemoryAllocation => ERR_MEMORY_ALLOCATION,
            Self::InvalidDateTime => ERR_INVALID_DATETIME_FORMAT,
            Self::DateTimeFieldOverflow => ERR_DATETIME_FIELD_OVERFLOW,
            Self::InvalidParameterSize(_) | Self::InvalidDecimalDigits(_) => {
                ERR_INVALID_PARAM_PRECISION_OR_SCALE
            }
            Self::UnsupportedSqlType(_) => ERR_PARAM_SQL_TYPE_NOT_IMPLEMENTED,
            Self::ConversionNotImplemented => ERR_PARAM_CONVERSION_NOT_IMPLEMENTED,
            Self::MissingUdtTypeName => ERR_MISSING_UDT_TYPE_NAME,
            Self::MissingTableTypeName => ERR_MISSING_TVP_TYPE_NAME,
            Self::InvalidTvpRowCount => ERR_INVALID_ATTRIBUTE_VALUE,
            Self::TvpColumnDataAtExec(_) => ERR_OPTIONAL_FEATURE_NOT_IMPLEMENTED,
            Self::TvpCellConversion { diagnostic, .. } => diagnostic,
            Self::TvpColumnUnbound(_) => ERR_UNBOUND_PARAMETER,
            Self::Value(ConvError::OutOfRange) => ERR_NUMERIC_OUT_OF_RANGE,
            Self::Vector(error) => error.diag(),
            // Exhaustiveness backstop; parameters use Self::DateTimeFieldOverflow.
            Self::Value(ConvError::DatetimeFieldOverflow) => ERR_DATETIME_FIELD_OVERFLOW,
            Self::Value(ConvError::InvalidDatetimeFormat) => ERR_INVALID_DATETIME_FORMAT,
            Self::Value(ConvError::InvalidCharacterValue) => ERR_INVALID_CHARACTER_VALUE,
            Self::Value(ConvError::Internal) => ERR_INTERNAL_CONVERSION,
            // Backstop only: parameter legality is settled by the bind-time
            // matrix, and `NotHandledHere` is an internal routing signal that is
            // never meant to reach an application.
            Self::Value(ConvError::Restricted | ConvError::NotHandledHere) => {
                ERR_RESTRICTED_DATA_TYPE
            }
        }
    }
}

pub(crate) fn reserve_dae_buffer(
    buffer: &mut Vec<u8>,
    additional: usize,
) -> Result<(), ParamBuildError> {
    buffer
        .try_reserve(additional)
        .map_err(|_| ParamBuildError::MemoryAllocation)
}

/// True for the ODBC directions whose value the server has to send back.
///
/// A text-route return assignment is an output variable; direct RPC return
/// status is omitted from the argument list by the execution router.
pub(crate) fn is_output_direction(input_output_type: SqlSmallInt) -> bool {
    matches!(
        input_output_type,
        crate::api::odbc_types::SQL_PARAM_INPUT_OUTPUT
    ) || is_output_only(input_output_type)
}

pub(crate) fn is_output_only(input_output_type: SqlSmallInt) -> bool {
    matches!(
        input_output_type,
        crate::api::odbc_types::SQL_PARAM_OUTPUT | crate::api::odbc_types::SQL_RETURN_VALUE
    )
}

/// Output-only length buffers are destinations, never input indicators.
///
/// # Safety
/// For an input or input/output binding, each non-null octet-length pointer
/// must be readable for one `SqlLen`.
pub(crate) unsafe fn data_at_exec_indicator(param: &BoundParam) -> Option<SqlLen> {
    if is_output_only(param.input_output_type) || param.octet_length_ptr.is_null() {
        return None;
    }
    let indicator = unsafe { param.octet_length_ptr.read_unaligned() };
    is_data_at_exec_indicator(indicator).then_some(indicator)
}

/// # Safety
/// The binding's non-null indicator pointers must remain readable.
pub(crate) unsafe fn tvp_cell_data_at_exec_indicator(param: &BoundParam) -> Option<SqlLen> {
    if !param.strlen_or_ind_ptr.is_null()
        && unsafe { param.strlen_or_ind_ptr.read_unaligned() } == SQL_NULL_DATA
    {
        return None;
    }
    unsafe { data_at_exec_indicator(param) }
}

/// Converts a bound parameter into an RPC parameter, optionally named
/// (`@P1`-style).
///
/// # Safety
/// See [`bound_param_to_value_with_outcome`].
#[inline]
#[cfg(any(test, fuzzing))]
pub(crate) unsafe fn bound_param_to_rpc(
    name: impl Into<Option<String>>,
    param: &BoundParam,
    udt_names: Option<&UdtNames>,
    long_as_max: bool,
) -> Result<(RpcParameter, ConvOk), ParamBuildError> {
    let name = name.into().map(ParameterName::Text);
    unsafe { bound_param_to_rpc_encoded(name, param, udt_names, long_as_max, ClientEncoding::UTF8) }
}

/// # Safety
/// Same buffer contract as [`bound_param_to_rpc`].
pub(crate) unsafe fn bound_param_to_rpc_encoded(
    name: Option<ParameterName>,
    param: &BoundParam,
    udt_names: Option<&UdtNames>,
    long_as_max: bool,
    encoding: ClientEncoding,
) -> Result<(RpcParameter, ConvOk), ParamBuildError> {
    unsafe { bound_param_to_rpc_inner(name, param, udt_names, long_as_max, encoding, true) }
}

/// # Safety
/// Same buffer contract as [`bound_param_to_rpc_encoded`].
unsafe fn bound_param_to_rpc_inner(
    name: Option<ParameterName>,
    param: &BoundParam,
    udt_names: Option<&UdtNames>,
    long_as_max: bool,
    encoding: ClientEncoding,
    ordinary_input: bool,
) -> Result<(RpcParameter, ConvOk), ParamBuildError> {
    let ((value, type_metadata), outcome) =
        if ordinary_input && unsafe { is_untyped_vector_null(param) } {
            ((SqlType::VarcharMax(None), None), ConvOk::Exact)
        } else {
            match unsafe { vector_struct_shape(param) }? {
                Some(value) => ((value, None), ConvOk::Exact),
                None => unsafe { bound_param_to_value_encoded(param, udt_names, encoding) }?,
            }
        };
    // BY_REF_VALUE is what makes the server send a RETURNVALUE token back for
    // this parameter; without it an OUTPUT binding would be sent as a plain
    // input and silently produce nothing.
    let status = if is_output_direction(param.input_output_type) {
        StatusFlags::BY_REF_VALUE
    } else {
        StatusFlags::NONE
    };
    let value = if long_as_max {
        legacy_lob_to_max(value)
    } else {
        value
    };
    let parameter = RpcParameter::new(name, status, value);
    let mut parameter = match type_metadata {
        Some(metadata) => parameter.with_type_metadata(metadata),
        None => parameter,
    };
    if param.sql_type == SQL_LONGVARCHAR {
        parameter =
            parameter.with_narrow_string_byte_limit(param.column_size.min(SQL_PREC_TEXTIMAGE));
    }
    if matches!(param.sql_type, SQL_NUMERIC | SQL_DECIMAL) {
        // The IPD defines @params; the numeric fast path can retain a different
        // precision/scale in the incoming SQL_NUMERIC_STRUCT wire value.
        let declaration = decimal_metadata(param.column_size, param.decimal_digits)?;
        if type_metadata != Some(declaration) {
            let precision = declaration
                .precision
                .ok_or(ParamBuildError::InvalidParameterSize(param.column_size))?;
            let scale = declaration
                .scale
                .ok_or(ParamBuildError::InvalidDecimalDigits(param.decimal_digits))?;
            parameter = parameter
                .with_numeric_declaration(precision, scale)
                .map_err(|error| {
                    tracing::error!(%error, "Inconsistent numeric RPC declaration");
                    ParamBuildError::Value(ConvError::Internal)
                })?;
        }
    }
    Ok((parameter, outcome))
}

/// Builds the declaration template for a buffered data-at-execution parameter.
///
/// The application value is not read: the typed NULL supplies the target SQL
/// type and metadata, while the actual value is converted after `SQLPutData`.
///
/// # Safety
/// The binding's metadata must be valid; its value buffer is never accessed.
pub(crate) unsafe fn buffered_dae_template(
    name: Option<ParameterName>,
    param: &BoundParam,
    udt_names: Option<&UdtNames>,
    long_as_max: bool,
) -> Result<RpcParameter, ParamBuildError> {
    let mut null_indicator = SQL_NULL_DATA;
    let mut template = *param;
    template.strlen_or_ind_ptr = &mut null_indicator;
    template.octet_length_ptr = std::ptr::null_mut();
    // The value pointer is an application token here, not a vector struct.
    template.parameter_value_ptr = std::ptr::null_mut();
    let (parameter, _) = unsafe {
        bound_param_to_rpc_inner(
            name,
            &template,
            udt_names,
            long_as_max,
            ClientEncoding::UTF8,
            false,
        )
    }?;
    parameter
        .into_deferred_data_at_exec()
        .map_err(|_| ParamBuildError::Value(ConvError::Internal))
}

/// # Safety
/// Each non-null indicator or octet-length pointer must address a readable `SqlLen`.
pub(crate) unsafe fn is_untyped_vector_null(param: &BoundParam) -> bool {
    param.sql_type == SQL_SS_VECTOR
        && !is_output_only(param.input_output_type)
        && param.parameter_value_ptr.is_null()
        && !param.strlen_or_ind_ptr.is_null()
        && unsafe { param.strlen_or_ind_ptr.read_unaligned() } == SQL_NULL_DATA
        && unsafe { data_at_exec_indicator(param) }.is_none()
}

/// msodbcsql checks an input vector's bound struct against `BufferLength`
/// before converting the value (`sqlccmd.cpp:7743-7773`): the size first
/// (`22027`), then the dimension (`22028`) and base type (`22029`). The value's
/// own conversion repeats the checks on its length (`VerifyVectorStruct`). A
/// NULL is declared from the same struct, so the declaration matches the
/// dimension `SQL_CA_SS_VECTOR_DIMENSION` reports. Neither reads `ColumnSize`
/// or `DecimalDigits` (`CheckSqlPrecScale` has no vector check,
/// `sqlcdesc.cpp:11834`).
///
/// Returns the NULL's declaration, or `None` to convert the value. Bindings
/// without a struct are not checked: ordinary NULL pointers are handled by
/// the RPC caller; data-at-execution takes its shape from `ColumnSize` as
/// msodbcsql does (`:7698`), and TVP cells are fixed by their column
/// definitions.
///
/// # Safety
/// A non-null value pointer must address a readable vector struct.
unsafe fn vector_struct_shape(param: &BoundParam) -> Result<Option<SqlType>, ParamBuildError> {
    let with_struct = param.sql_type == SQL_SS_VECTOR
        && !is_output_only(param.input_output_type)
        && matches!(param.c_type, SQL_C_SS_VECTOR | SQL_C_BINARY)
        && !param.parameter_value_ptr.is_null();
    if !with_struct {
        return Ok(None);
    }
    let indicator = (!param.strlen_or_ind_ptr.is_null())
        .then(|| unsafe { param.strlen_or_ind_ptr.read_unaligned() });
    if indicator.is_some_and(is_data_at_exec_indicator) {
        return Ok(None);
    }
    let (dimensions, base_type) = unsafe {
        crate::conversion::vector::read_struct_shape(param.parameter_value_ptr, param.buffer_length)
    }
    .map_err(ParamBuildError::Vector)?;
    Ok((indicator == Some(SQL_NULL_DATA)).then_some(SqlType::Vector(None, dimensions, base_type)))
}

/// Reads the application's value buffer and produces the corresponding
/// [`SqlType`].
///
/// # Safety
/// See [`bound_param_to_value_with_outcome`].
#[cfg(test)]
pub(crate) unsafe fn bound_param_to_value(
    param: &BoundParam,
) -> Result<TypedValue, ParamBuildError> {
    unsafe { bound_param_to_value_with_outcome(param, None) }.map(|(value, _)| value)
}

/// Same, for the UDT cases that need an identity the binding no longer carries.
///
/// # Safety
/// See [`bound_param_to_value_with_outcome`].
#[cfg(test)]
pub(crate) unsafe fn bound_param_to_value_named(
    param: &BoundParam,
    udt_names: Option<&UdtNames>,
) -> Result<TypedValue, ParamBuildError> {
    unsafe { bound_param_to_value_with_outcome(param, udt_names) }.map(|(value, _)| value)
}

/// # Safety
/// Input and input/output value buffers must be readable for the indicated
/// length, and their non-null indicator pointers must address an initialized
/// `SqlLen`. Output-only buffers are not read.
#[inline]
unsafe fn bound_param_to_value_with_outcome(
    param: &BoundParam,
    udt_names: Option<&UdtNames>,
) -> Result<(TypedValue, ConvOk), ParamBuildError> {
    unsafe { bound_param_to_value_encoded(param, udt_names, ClientEncoding::UTF8) }
}

/// # Safety
/// Same application-buffer contract as [`bound_param_to_value_with_outcome`].
unsafe fn bound_param_to_value_encoded(
    param: &BoundParam,
    udt_names: Option<&UdtNames>,
    encoding: ClientEncoding,
) -> Result<(TypedValue, ConvOk), ParamBuildError> {
    if is_output_only(param.input_output_type) {
        return typed_null(
            param.sql_type,
            param.column_size,
            param.decimal_digits,
            udt_names,
        )
        .map(|value| (value, ConvOk::Exact));
    }
    // NULL is settled from the indicator alone, so a typed NULL never reads the
    // value buffer.
    let len_spec = match unsafe { read_indicator(param) }? {
        Indicator::Null => {
            return typed_null(
                param.sql_type,
                param.column_size,
                param.decimal_digits,
                udt_names,
            )
            .map(|value| (value, ConvOk::Exact));
        }
        Indicator::Length(len) => len,
    };

    // The indicator check above establishes that the value pointer is non-null.
    // These pairs have identical widths and signedness, so no range check is needed.
    let ptr = param.parameter_value_ptr;
    let native_integer = match (param.c_type, param.sql_type) {
        (SQL_C_TINYINT | SQL_C_UTINYINT, SQL_TINYINT) => Some(SqlType::TinyInt(Some(unsafe {
            ptr.cast::<u8>().read_unaligned()
        }))),
        (SQL_C_SHORT | SQL_C_SSHORT, SQL_SMALLINT) => Some(SqlType::SmallInt(Some(unsafe {
            ptr.cast::<i16>().read_unaligned()
        }))),
        (SQL_C_LONG | SQL_C_SLONG, SQL_INTEGER) => Some(SqlType::Int(Some(unsafe {
            ptr.cast::<i32>().read_unaligned()
        }))),
        (SQL_C_SBIGINT, SQL_BIGINT) => Some(SqlType::BigInt(Some(unsafe {
            ptr.cast::<i64>().read_unaligned()
        }))),
        _ => None,
    };
    if let Some(value) = native_integer {
        return Ok(((value, None), ConvOk::Exact));
    }

    if param.sql_type == SQL_SS_JSON
        && param.c_type == SQL_C_WCHAR
        && len_spec >= 0
        && len_spec % 2 != 0
    {
        return Err(ParamBuildError::InvalidBufferLength);
    }
    let app_value = if param.c_type == SQL_C_BINARY && param.sql_type == SQL_SS_VECTOR {
        let length = if len_spec == SqlLen::from(crate::api::odbc_types::SQL_NTS) {
            param.buffer_length
        } else {
            len_spec
        };
        AppValue::Vector(
            unsafe { crate::conversion::vector::read(param.parameter_value_ptr, length) }
                .map_err(ParamBuildError::Vector)?,
        )
    } else {
        unsafe { read_param_value(param, len_spec) }?
    };
    let family =
        sql_family(param.sql_type).ok_or(ParamBuildError::UnsupportedSqlType(param.sql_type))?;

    let value = match (app_value, family) {
        (AppValue::Vector(value), SqlFamily::Vector) => {
            let dimensions = value.dimension_count();
            let base_type = value.base_type();
            SqlType::Vector(Some(value), dimensions, base_type)
        }
        (AppValue::NarrowText(_) | AppValue::WideText(_), SqlFamily::Vector) => {
            return Err(ParamBuildError::Value(ConvError::Restricted));
        }
        // Binary native JSON is opaque UTF-8 wire data; SQL Server validates it.
        (AppValue::Binary(bytes), SqlFamily::Json) => SqlType::Json(Some(SqlJson::new(bytes))),
        (AppValue::NarrowText(bytes), SqlFamily::Json) if encoding.is_utf8() => {
            SqlType::Json(Some(SqlJson::new(bytes)))
        }
        (text @ (AppValue::NarrowText(_) | AppValue::WideText(_)), SqlFamily::Json) => {
            SqlType::Json(Some(SqlJson::new(json_input_text(text, encoding)?)))
        }
        (AppValue::Integer(v), SqlFamily::Integer) => convert_integer_sql(param.sql_type, v)?,
        (AppValue::NarrowText(bytes), SqlFamily::Character) => {
            convert_character_sql(param.sql_type, param.column_size, AppText::Utf8(bytes))?
        }
        (AppValue::WideText(bytes), SqlFamily::Character) => {
            convert_character_sql(param.sql_type, param.column_size, AppText::Utf16(bytes))?
        }
        (AppValue::Binary(bytes), SqlFamily::Binary) => {
            convert_binary_sql(param.sql_type, param.column_size, bytes)?
        }
        (AppValue::Integer(v), SqlFamily::Character) => {
            convert_character_sql(param.sql_type, param.column_size, integer_as_text(v))?
        }
        (AppValue::NarrowText(bytes), SqlFamily::Integer) => {
            integer_from_text(param.sql_type, AppText::Utf8(bytes))?
        }
        (AppValue::WideText(bytes), SqlFamily::Integer) => {
            integer_from_text(param.sql_type, AppText::Utf16(bytes))?
        }
        (AppValue::Bit(v), SqlFamily::Bit) => SqlType::Bit(Some(v)),
        (AppValue::Double(v), SqlFamily::Float) => convert_float_sql(param.sql_type, v)?,
        (AppValue::Float(v), SqlFamily::Float) => convert_real_sql(param.sql_type, v),
        (AppValue::Guid(g), SqlFamily::Guid) => SqlType::Uuid(Some(guid_to_uuid(g))),
        (AppValue::DateTime(p), SqlFamily::DateTime) => {
            return convert_datetime_sql(param.sql_type, param.decimal_digits, p)
                .map(|value| (value, ConvOk::Exact));
        }
        (AppValue::NarrowText(bytes), SqlFamily::DateTime) => {
            return datetime_from_text(param, AppText::Utf8(bytes))
                .map(|value| (value, ConvOk::Exact));
        }
        (AppValue::WideText(bytes), SqlFamily::DateTime) => {
            return datetime_from_text(param, AppText::Utf16(bytes))
                .map(|value| (value, ConvOk::Exact));
        }
        // `xml` is UTF-16LE on the wire, which is exactly what a `SQL_C_WCHAR`
        // buffer already holds, so the wide path moves the allocation through.
        (AppValue::WideText(bytes), SqlFamily::Xml) => SqlType::Xml(Some(SqlXml { bytes })),
        (AppValue::NarrowText(bytes), SqlFamily::Xml) => SqlType::Xml(Some(SqlXml::from(
            String::from_utf8_lossy(&bytes).into_owned(),
        ))),
        // Decimal is the one off-diagonal pairing this milestone carries, and it
        // is not optional: `SQL_C_DEFAULT` resolves `SQL_DECIMAL` to
        // `SQL_C_CHAR`, so without it every defaulted decimal binding fails.
        (AppValue::NarrowText(bytes), SqlFamily::Decimal) => {
            return decimal_from_text(param, AppText::Utf8(bytes))
                .map(|value| (value, ConvOk::Exact));
        }
        (AppValue::WideText(bytes), SqlFamily::Decimal) => {
            return decimal_from_text(param, AppText::Utf16(bytes))
                .map(|value| (value, ConvOk::Exact));
        }
        (AppValue::Numeric(value), SqlFamily::Decimal) => {
            return decimal_from_numeric(param, value);
        }
        (AppValue::NarrowText(bytes), SqlFamily::Variant) => variant_of(convert_character_sql(
            SQL_VARCHAR,
            variant_column_size(param.column_size, SQL_VARCHAR),
            AppText::Utf8(bytes),
        )?),
        (AppValue::WideText(bytes), SqlFamily::Variant) => variant_of(convert_character_sql(
            SQL_WVARCHAR,
            variant_column_size(param.column_size, SQL_WVARCHAR),
            AppText::Utf16(bytes),
        )?),
        // msodbcsql picks a variant's inner type from the C type alone:
        // `CTypeToSqlType` (`sqlcprot.h`) answers `SQL_VARBINARY` for a binary
        // buffer.
        (AppValue::Binary(bytes), SqlFamily::Variant) => variant_of(convert_binary_sql(
            SQL_VARBINARY,
            variant_column_size(param.column_size, SQL_VARBINARY),
            bytes,
        )?),
        // A UDT's payload is its `IBinarySerialize` form, which the driver
        // passes through untouched - there is nothing to convert, only to name.
        //
        // Binary only. `fValidConversion` also admits `SQL_C_CHAR` and
        // `SQL_C_WCHAR`, but msodbcsql hex-decodes those rather than passing
        // them through - `rgbTRANSTYPE*` gives `SQL_UDT_MAPPED` a
        // `SQL_C_BINARY` transfer type (`sqlcmisc.cpp:67`, `:178`, `:217`), so
        // `ConvertLongData` misses its pass-through guard
        // (`sqlccnvt.cpp:874-877`) and reaches the character-to-binary
        // conversion at `sqlccnvt.cpp:1014-1016`, which treats the buffer as
        // hex text and folds each two characters into one byte - the `cbMax*2`
        // checks at `sqlcfunc.cpp:3048-3063` corroborate that ratio. Sending
        // the buffer verbatim instead would put different bytes on the wire
        // for the same binding, so those rows stay out of the conversion
        // matrix and are refused at bind rather than shipped divergent.
        //
        // Source reading only, unmeasured on retail. Closing it needs a
        // both-legs run binding `SQL_C_CHAR` against a `hierarchyid` with
        // `SQL_DRIVER_VER` recorded, which decides whether to implement the
        // decode here or register the difference. Note `SQL_NTS` is unusable
        // for that binding: a serialized `hierarchyid` contains embedded nulls,
        // so the length must be explicit. AB#48815.
        // A bounded declaration bounds the payload. msodbcsql checks
        // `cbData > min(cbColDef, SQL_PREC_UDT)` and raises `22001`
        // (`sqlcfunc.cpp:2681-2696`), skipping the check entirely when
        // `ColumnSize` is `SQL_SS_LENGTH_UNLIMITED` - which is what `fIsVarMax`
        // means for a UDT (`sqlcfunc.cpp:2577-2584`).
        //
        // Hard reject, deliberately unlike the `varbinary` arm right above it
        // in the reference: that one calls `CheckTrailingZeros` and trims a
        // zero-only overflow (`sqlcfunc.cpp:2606-2616`), the behaviour this
        // driver mirrors in `trim_zero_overflow`. The UDT arm has no such call,
        // so trimming here would accept a payload msodbcsql refuses.
        //
        // The data-at-execution path does the opposite and that is correct:
        // `ValidatePutDataLength` routes a UDT through `IsSQLBinary`
        // (`sqlcprot.h:1294`) and does trim there (`sqlccmd.cpp:11192-11215`).
        // msodbcsql is asymmetric between its two paths, so `dae_length_limit`
        // is too rather than being made to agree with this arm.
        (AppValue::Binary(bytes), SqlFamily::Udt) => {
            if param.column_size != SQL_PREC_UNLIMITED
                && bytes.len() > param.column_size.min(SQL_PREC_UDT)
            {
                return Err(ParamBuildError::StringTruncation);
            }
            SqlType::Udt(udt_type_name(udt_names)?, Some(bytes))
        }
        _ => return Err(ParamBuildError::ConversionNotImplemented),
    };

    Ok(((value, None), ConvOk::Exact))
}

/// Returns `true` when `indicator` is a data-at-execution value
/// (`SQL_DATA_AT_EXEC` or any value at or below `SQL_LEN_DATA_AT_EXEC_OFFSET`).
pub(crate) fn is_data_at_exec_indicator(indicator: SqlLen) -> bool {
    indicator == SQL_DATA_AT_EXEC || indicator <= SQL_LEN_DATA_AT_EXEC_OFFSET
}

/// UTF-16 code units contributed by a single UTF-8 byte.
///
/// Classified from the byte alone, which is what lets the bound below survive a
/// character split across two `SQLPutData` calls without carrying state: a
/// continuation byte belongs to a character already counted at its lead, and a
/// four-byte lead is exactly the one that decodes to a surrogate pair. A
/// sequence broken across chunks therefore has its lead counted in the first and
/// its continuations counted as nothing in the second, for the same total.
///
/// Malformed input is the one case this under-counts: a continuation byte with
/// no lead costs nothing here, while the materialized path repairs it to one
/// `U+FFFD` and charges a unit for it. So `[0x80, b'a']` against `varchar(1)`
/// fits when streamed and is `22001` when buffered -- the same binding, decided
/// by its plan. Closing it needs decoder state carried across calls, since a
/// continuation may legitimately belong to a lead in the previous chunk;
/// classifying bytes in isolation cannot tell the two apart. The value is not
/// corrupted either way -- it reaches the server, which enforces the column
/// width -- so the divergence is a late `22001` rather than data loss. Tracked
/// under AB#47590.
fn utf16_units_of_utf8_byte(byte: u8) -> usize {
    if byte & 0b1100_0000 == 0b1000_0000 {
        0
    } else if byte & 0b1111_1000 == 0b1111_0000 {
        2
    } else {
        1
    }
}

/// The unit a declaration's `ColumnSize` is counted in, and how much of it fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaeBound {
    /// Application-buffer bytes. Binary counts them directly, and a
    /// `SQL_C_WCHAR` character is a fixed two of them, so both are exact.
    Bytes(usize),
    /// UTF-16 code units of a UTF-8 buffer for a wide SQL target.
    Utf16Units(usize),
    /// Bytes after the value has been transcoded into the narrow target's
    /// collation encoding.
    EncodedBytes(usize),
}

/// How much a buffered parameter may accept, and what its overflow is allowed
/// to be made of.
///
/// Only produced for a same-family pairing, where the C type fixes the unit
/// unambiguously; a cross-family value's units do not correspond, so its bound
/// is left to the close-time converter instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DaeLengthLimit {
    /// Maximum total the parameter may accept, in the unit named by the bound.
    bound: DaeBound,
    /// One unit of padding whose overflow is dropped rather than reported:
    /// `0x00` for binary, a blank for character, in the buffer's own encoding.
    ///
    /// A UDT trims here even though the materialized path refuses: msodbcsql
    /// is itself asymmetric between the two. `ValidatePutDataLength`'s
    /// `SQL_C_BINARY` arm tests `IsSQLBinary`, which includes `SQL_UDT_MAPPED`
    /// (`sqlcprot.h:1294`), and trims a zero-only overflow via
    /// `CheckTrailingZeros` (`sqlccmd.cpp:11192-11215`) - where
    /// `ParamToSQLType`'s `SQL_UDT_MAPPED` arm has no such call
    /// (`sqlcfunc.cpp:2681-2696`). Source reading only; a retail measurement
    /// recording `SQL_DRIVER_VER` would close it.
    pad_unit: &'static [u8],
}

impl DaeLengthLimit {
    /// `true` when a chunk can end part-way through this bound's unit, so
    /// `fit_chunk` may hold bytes back between calls.
    pub(crate) fn carries_partial_units(&self) -> bool {
        !self.requires_encoded_input() && self.pad_unit.len() > 1
    }

    pub(crate) fn requires_encoded_input(&self) -> bool {
        matches!(self.bound, DaeBound::EncodedBytes(_))
    }

    /// Applies the limit to one chunk of a multi-call sequence, carrying a unit
    /// the chunk ended part-way through into the next call.
    ///
    /// `carry` holds the bytes of an incomplete pad-unit-sized element -- for
    /// `SQL_C_WCHAR`, the first byte of a code unit whose second byte arrives in
    /// the following `SQLPutData`. Measuring that byte here would shift every
    /// later chunk off the application's code-unit grid, and *dropping* it would
    /// silently change the value: "abc" split as `[61 00 62]` + `[00 63 00]`
    /// would reassemble as `U+0061 U+6300`. Carrying it keeps the sequence
    /// aligned and the value intact.
    ///
    /// Returns the bytes to keep and the units they consumed. The caller
    /// releases anything still carried when the value ends, so a value that
    /// genuinely ends mid-unit still reaches the wire rather than vanishing.
    pub(crate) fn fit_chunk(
        &self,
        carry: &mut Vec<u8>,
        chunk: &[u8],
        already: usize,
    ) -> Result<(Vec<u8>, usize), ParamBuildError> {
        let unit = self.pad_unit.len();
        // Whatever was held back joins the front of this chunk, so the two
        // halves of a split unit are measured as the one element they are. The
        // caller reserves this buffer before entry, and returning it directly
        // avoids a second infallible allocation for the kept prefix.
        let mut joined = std::mem::take(carry);
        reserve_dae_buffer(&mut joined, chunk.len())?;
        joined.extend_from_slice(chunk);
        let whole = if unit <= 1 {
            joined.len()
        } else {
            joined.len() - joined.len() % unit
        };
        reserve_dae_buffer(carry, joined.len() - whole)?;
        carry.extend_from_slice(&joined[whole..]);

        let (kept, consumed) = self.fit(&joined[..whole], already)?;
        let kept_len = kept.len();
        joined.truncate(kept_len);
        Ok((joined, consumed))
    }

    /// Applies the limit to one chunk given the total already accepted,
    /// returning the prefix that may be kept and the units it consumed.
    ///
    /// `already` and the returned count are both in the bound's own unit, so a
    /// caller accumulates the return value rather than the kept byte length.
    ///
    /// Mirrors every same-family arm of msodbcsql's `SQLPutData`
    /// (`sqlccmd.cpp:10985-11218`): the bound is compared against the
    /// *accumulated* length rather than the chunk alone, an overflow made
    /// entirely of padding is trimmed away, and any other overflow is `22001`.
    /// Applying it here rather than at close is what puts the diagnostic on the
    /// same call msodbcsql puts it on.
    pub(crate) fn fit<'a>(
        &self,
        chunk: &'a [u8],
        already: usize,
    ) -> Result<(&'a [u8], usize), ParamBuildError> {
        // Measured on whole units only. A chunk that ends part-way through one
        // is realigned by `fit_chunk`, which carries the partial element into
        // the next call rather than letting it shift the grid, so across a
        // multi-call sequence nothing is lost. `fit_chunk` is the only
        // production caller and always hands over a whole-unit slice, making
        // the mask below a defensive no-op there.
        //
        // It floors what a single-call caller is *measured* against, mirroring
        // msodbcsql's `cbValue &= ~(SQLULEN)1` in `ValidatePutDataLength` --
        // which masks a local copy governing the length check, and runs after
        // the bytes have already been pushed. That floors the measurement, not
        // the payload: msodbcsql streams the odd byte.
        let unit = self.pad_unit.len();
        let chunk = match unit {
            0 | 1 => chunk,
            _ => &chunk[..chunk.len() - chunk.len() % unit],
        };

        let (split, consumed) = match self.bound {
            DaeBound::Bytes(max) | DaeBound::EncodedBytes(max) => {
                let keep = max.saturating_sub(already);
                if chunk.len() <= keep {
                    return Ok((chunk, chunk.len()));
                }
                (keep, keep)
            }
            DaeBound::Utf16Units(max) => {
                let keep = max.saturating_sub(already);
                let mut units = 0;
                let mut split = chunk.len();
                for (i, &byte) in chunk.iter().enumerate() {
                    let cost = utf16_units_of_utf8_byte(byte);
                    // A continuation byte costs nothing, so it always stays with
                    // the lead that paid for it rather than starting an overflow
                    // of its own.
                    if units + cost > keep {
                        split = i;
                        break;
                    }
                    units += cost;
                }
                if split == chunk.len() {
                    return Ok((chunk, units));
                }
                (split, units)
            }
        };

        // The overflow is now a whole number of units, so padding is recognised
        // by comparison alone.
        let overflow = &chunk[split..];
        if !overflow.chunks(unit).all(|unit| unit == self.pad_unit) {
            return Err(ParamBuildError::StringTruncation);
        }
        Ok((&chunk[..split], consumed))
    }
}

/// The `ColumnSize` bound a buffered parameter is held to as its chunks arrive,
/// or `None` when the bound cannot be expressed in buffer bytes and is left to
/// the close-time conversion.
pub(crate) fn dae_length_limit(
    c_type: SqlSmallInt,
    sql_type: SqlSmallInt,
    column_size: usize,
) -> Result<Option<DaeLengthLimit>, ParamBuildError> {
    if sql_type == SQL_SS_VECTOR && matches!(c_type, SQL_C_SS_VECTOR | SQL_C_BINARY) {
        return Ok(None);
    }
    /// UTF-16LE blank, the pad unit for a `SQL_C_WCHAR` buffer.
    const BLANK_UTF16: &[u8] = &[b' ', 0];

    let (unit_bytes, pad_unit) = match c_type {
        SQL_C_WCHAR => (size_of::<u16>(), BLANK_UTF16),
        SQL_C_CHAR => (1, b" ".as_slice()),
        SQL_C_BINARY => (1, [0u8].as_slice()),
        other => return Err(ParamBuildError::UnsupportedCType(other)),
    };

    // A character pairing can be measured as chunks arrive. Wide targets use
    // UTF-16 units, while narrow targets are transcoded first and measured in
    // their collation encoding.
    //
    // Cross-*family* is the case that genuinely does not correspond: a binary
    // byte is not a character, so its bound is left to the close-time
    // conversion.
    //
    let same_unit = match c_type {
        // A UDT's payload is bytes the driver passes through untouched, so a
        // binary buffer's unit is already the declaration's unit - the same
        // correspondence `SqlFamily::Binary` has. Without this the bound went
        // unmeasured until close, letting a bounded UDT accumulate without
        // limit and reporting `22001` on `SQLParamData` instead of on the
        // `SQLPutData` that overflowed.
        SQL_C_BINARY => matches!(
            sql_family(sql_type),
            Some(SqlFamily::Binary) | Some(SqlFamily::Udt)
        ),
        SQL_C_CHAR | SQL_C_WCHAR => sql_family(sql_type) == Some(SqlFamily::Character),
        _ => false,
    };
    if !same_unit {
        return Ok(None);
    }

    // The ceiling each declaration imposes, in its own unit. `char`/`binary`
    // reject a zero `ColumnSize` where the variable-width types read it as the
    // `max` spelling, so both go through the same helpers the materialized path
    // uses rather than a second reading of the rules.
    let units = match sql_type {
        SQL_CHAR => Some(usize::from(fixed_length(
            column_size,
            SQL_PREC_BIGCHARBINARY,
        )?)),
        SQL_WCHAR => Some(usize::from(fixed_length(column_size, SQL_PREC_NCHAR)?)),
        SQL_BINARY => Some(usize::from(fixed_length(
            column_size,
            SQL_PREC_BIGCHARBINARY,
        )?)),
        SQL_VARCHAR => variable_length(column_size, SQL_PREC_BIGCHARBINARY).map(usize::from),
        SQL_WVARCHAR => variable_length(column_size, SQL_PREC_NCHAR).map(usize::from),
        SQL_VARBINARY => variable_length(column_size, SQL_PREC_BIGCHARBINARY).map(usize::from),
        // `text`/`ntext`/`image` carry no declared length but are still bounded
        // by `ColumnSize`, as they are on the materialized path.
        SQL_LONGVARCHAR => Some(column_size.min(SQL_PREC_TEXTIMAGE)),
        SQL_WLONGVARCHAR => Some(column_size.min(SQL_PREC_NTEXT)),
        SQL_LONGVARBINARY => Some(column_size.min(SQL_PREC_TEXTIMAGE)),
        // Same rule as the materialized arm: bounded by the declaration, and
        // unbounded at `SQL_SS_LENGTH_UNLIMITED`.
        SQL_SS_UDT => (column_size != SQL_PREC_UNLIMITED).then(|| column_size.min(SQL_PREC_UDT)),
        other => return Err(ParamBuildError::UnsupportedSqlType(other)),
    };

    let narrow_character_target =
        sql_family(sql_type) == Some(SqlFamily::Character) && !is_wide_character_sql_type(sql_type);

    Ok(units.map(|units| {
        if narrow_character_target {
            DaeLengthLimit {
                bound: DaeBound::EncodedBytes(units),
                pad_unit: b" ",
            }
        } else {
            DaeLengthLimit {
                bound: match c_type {
                    SQL_C_CHAR => DaeBound::Utf16Units(units),
                    _ => DaeBound::Bytes(units.saturating_mul(unit_bytes)),
                },
                pad_unit,
            }
        }
    }))
}

/// Builds the RPC parameter for a data-at-execution value that was buffered
/// rather than streamed, from the bytes `SQLPutData` collected.
///
/// Routed through [`bound_param_to_rpc`] over a binding that points at the
/// collected buffer, so a streamed value is declared and converted by exactly
/// the code a materialized one is: `ParameterType` picks the declaration,
/// `ColumnSize` bounds it with the same trim-or-`22001` rule, and a cross-family
/// pairing transcodes instead of being refused (AB#47590). XML remains
/// unlimited because collecting a DAE value to preserve bind order does not
/// change the application's execution-time indicator.
///
/// `is_null` carries a parameter that `SQLPutData` marked `SQL_NULL_DATA`, which
/// must produce a typed NULL rather than an empty value.
///
/// LONG values keep the MAX/PLP framing they would have streamed with, as
/// msodbcsql's `PutParamData` does; LongAsMax selects only their declaration.
#[cfg(test)]
pub(crate) fn buffered_dae_to_rpc(
    name: String,
    binding: &BoundParam,
    udt_names: Option<&UdtNames>,
    buffer: &[u8],
    is_null: bool,
    long_as_max: bool,
) -> Result<(RpcParameter, ConvOk), ParamBuildError> {
    buffered_dae_to_rpc_encoded(
        Some(ParameterName::Text(name)),
        binding,
        udt_names,
        buffer,
        is_null,
        long_as_max,
        ClientEncoding::UTF8,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn buffered_dae_to_rpc_encoded(
    name: Option<ParameterName>,
    binding: &BoundParam,
    udt_names: Option<&UdtNames>,
    buffer: &[u8],
    is_null: bool,
    long_as_max: bool,
    encoding: ClientEncoding,
) -> Result<(RpcParameter, ConvOk), ParamBuildError> {
    let mut indicator: SqlLen = if is_null {
        SQL_NULL_DATA
    } else {
        SqlLen::try_from(buffer.len()).map_err(|_| ParamBuildError::StringTruncation)?
    };
    let mut vector_header = buffered_vector_header(binding, buffer, is_null)?;
    if let Some(header) = vector_header.as_ref() {
        check_put_vector_shape(binding, header)?;
    }
    let mut synthetic = buffered_dae_binding(binding, buffer, &mut indicator);
    if let Some(header) = vector_header.as_mut() {
        synthetic.parameter_value_ptr = (&raw mut *header).cast();
    }
    let (parameter, outcome) =
        unsafe { bound_param_to_rpc_inner(name, &synthetic, udt_names, true, encoding, false) }?;
    let declaration = match binding.sql_type {
        SQL_LONGVARCHAR | SQL_WLONGVARCHAR | SQL_LONGVARBINARY => {
            dae_streamed_declaration(binding.sql_type, binding.column_size, long_as_max)?
        }
        _ => None,
    };
    let parameter = match declaration {
        Some(declaration) => parameter.with_streamed_declaration(declaration),
        None => parameter,
    };
    Ok((parameter, outcome))
}

pub(crate) fn buffered_dae_to_value(
    binding: &BoundParam,
    buffer: &mut Vec<u8>,
    is_null: bool,
    client_encoding: ClientEncoding,
) -> Result<(SqlType, ConvOk), ParamBuildError> {
    if binding.sql_type == SQL_SS_JSON {
        if is_null {
            return Ok((SqlType::NVarcharMax(None), ConvOk::Exact));
        }
        let value = match binding.c_type {
            SQL_C_CHAR => AppValue::NarrowText(std::mem::take(buffer)),
            SQL_C_WCHAR => AppValue::WideText(std::mem::take(buffer)),
            SQL_C_BINARY => AppValue::Binary(std::mem::take(buffer)),
            other => return Err(ParamBuildError::UnsupportedCType(other)),
        };
        return json_tvp_input_text(value, client_encoding)
            .map(|text| (SqlType::NVarcharMax(Some(text)), ConvOk::Exact));
    }
    if !is_null
        && crate::conversion::parameter_value_stride(binding.c_type, 0)
            .is_some_and(|width| buffer.len() < width)
    {
        return Err(ParamBuildError::InvalidBufferLength);
    }
    let mut indicator: SqlLen = if is_null {
        SQL_NULL_DATA
    } else {
        SqlLen::try_from(buffer.len()).map_err(|_| ParamBuildError::StringTruncation)?
    };
    let mut vector_header = buffered_vector_header(binding, buffer, is_null)?;
    let mut synthetic = buffered_dae_binding(binding, buffer, &mut indicator);
    if let Some(header) = vector_header.as_mut() {
        synthetic.parameter_value_ptr = (&raw mut *header).cast();
    }
    if synthetic.c_type == SQL_C_NUMERIC
        && matches!(sql_family(synthetic.sql_type), Some(SqlFamily::Decimal))
    {
        return unsafe { numeric_tvp_cell_value(&synthetic) }.map(|value| (value, ConvOk::Exact));
    }
    let ((value, _), outcome) = unsafe { bound_param_to_value_with_outcome(&synthetic, None) }?;
    Ok((value, outcome))
}

fn buffered_dae_binding(binding: &BoundParam, buffer: &[u8], indicator: &mut SqlLen) -> BoundParam {
    let mut synthetic = *binding;
    // Points at the collected bytes for the duration of this call only, which
    // is where the ODBC contract the materialized path relies on is met: the
    // buffer outlives the conversion and is not aliased while it runs.
    //
    // Both indicator pointers are repointed. `read_indicator` takes NULL from
    // `strlen_or_ind_ptr` and the *length* from `octet_length_ptr`, so leaving
    // the latter aimed at the application's buffer would hand the conversion
    // the `SQL_DATA_AT_EXEC` marker that started this sequence and it would
    // reject the value as unstaged.
    synthetic.parameter_value_ptr = buffer.as_ptr().cast_mut().cast();
    synthetic.buffer_length = (*indicator).max(0);
    if *indicator == SQL_NULL_DATA {
        // A NULL put collected nothing to point at. msodbcsql declares a DAE
        // vector from `ColumnSize` (`sqlccmd.cpp:7700-7725`), not a struct.
        synthetic.parameter_value_ptr = std::ptr::null_mut();
    }
    synthetic.strlen_or_ind_ptr = &raw mut *indicator;
    synthetic.octet_length_ptr = &raw mut *indicator;
    synthetic
}

/// The shape msodbcsql declares a data-at-execution vector with: its
/// `ColumnSize` and `DecimalDigits` (`sqlccmd.cpp:7704-7708`, `:7725`). A
/// `SQL_LEN_DATA_AT_EXEC(n)` length must imply the same dimension, or the
/// execute fails with `22027` before asking for data (`:7712-7723`). The
/// comparison is strict there, so `SQL_LEN_DATA_AT_EXEC(0)` is not checked;
/// unlike msodbcsql, it does not read the value pointer as a struct either
/// (parity registry entry 52).
pub(crate) fn dae_vector_shape(
    binding: &BoundParam,
    indicator: SqlLen,
) -> Result<(u16, VectorBaseType), ParamBuildError> {
    let (dimensions, base_type) = vector_metadata(binding.column_size, binding.decimal_digits)?;
    if indicator < SQL_LEN_DATA_AT_EXEC_OFFSET {
        let length = usize::try_from(SQL_LEN_DATA_AT_EXEC_OFFSET - indicator).ok();
        let from_length = length
            .and_then(|length| length.checked_sub(size_of::<SqlSsVectorLayout>()))
            .map(|payload| payload / SQL_SS_VECTOR_ELEMENT_SIZE);
        if from_length != Some(usize::from(dimensions)) {
            return Err(ParamBuildError::Vector(
                crate::conversion::vector::VectorError::BufferSize,
            ));
        }
    }
    Ok((dimensions, base_type))
}

/// A data-at-execution vector is declared from its binding, so the struct
/// `SQLPutData` delivered must have that shape. msodbcsql sends it anyway and
/// the server refuses the mismatch; mssql-tds checks every vector against its
/// declaration before sending, so this driver refuses it first (parity
/// registry entry 52).
fn check_put_vector_shape(
    binding: &BoundParam,
    header: &SqlSsVectorLayout,
) -> Result<(), ParamBuildError> {
    use crate::conversion::vector::VectorError;
    let (dimensions, base_type) = vector_metadata(binding.column_size, binding.decimal_digits)?;
    if i32::from(header.dimensions) != i32::from(dimensions) {
        return Err(ParamBuildError::Vector(VectorError::BufferSize));
    }
    if crate::conversion::vector::base_type(header.base_type) != Ok(base_type) {
        return Err(ParamBuildError::Vector(VectorError::BaseType));
    }
    Ok(())
}

fn buffered_vector_header(
    binding: &BoundParam,
    buffer: &[u8],
    is_null: bool,
) -> Result<Option<SqlSsVectorLayout>, ParamBuildError> {
    if is_null
        || binding.sql_type != SQL_SS_VECTOR
        || !matches!(binding.c_type, SQL_C_SS_VECTOR | SQL_C_BINARY)
    {
        return Ok(None);
    }
    if buffer.len() < size_of::<SqlSsVectorLayout>() {
        return Err(ParamBuildError::Vector(
            crate::conversion::vector::VectorError::BufferSize,
        ));
    }
    // SAFETY: SQLPutData retained a complete struct followed by its owned float array.
    let mut header = unsafe { buffer.as_ptr().cast::<SqlSsVectorLayout>().read_unaligned() };
    header.data = unsafe {
        buffer
            .as_ptr()
            .add(size_of::<SqlSsVectorLayout>())
            .cast_mut()
            .cast()
    };
    Ok(Some(header))
}

/// How a data-at-execution parameter reaches the wire.
///
/// PLP framing is what makes streaming possible: the value body is an
/// unknown-length opener followed by length-prefixed chunks, so the parameter
/// header can go out before the total length is known. The types that can be
/// framed that way are exactly msodbcsql's `IsPartialLenType`
/// (`odbc/sqlcprot.h:1421`), and it keys the same decision on the *SQL type
/// alone* - `ColumnSize` does not enter into it, because a bounded declaration
/// is carried in the `@params` string while the value body stays a `max`
/// (AB#47590).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DaePlan {
    /// Streamed as PLP chunks, each transcoded on the way out.
    Stream(StreamedSqlType),
    /// Not PLP-framable: collect the chunks and convert the value whole, as
    /// msodbcsql's `WriteToExtBuffer` branch does for a fixed-length or
    /// small-maximum target (`odbc/sqlccmd.cpp:4913`).
    Buffer,
}

impl DaePlan {
    pub(crate) fn is_buffered(&self) -> bool {
        matches!(self, Self::Buffer)
    }
}

/// Chooses how a data-at-execution parameter reaches the wire.
///
/// Mirrors msodbcsql's `PutParamData` (`odbc/sqlccmd.cpp:4385`): a partial-length
/// SQL type streams its chunks, and everything else is cached until the value is
/// complete. The encoding difference between the buffer and the wire is handled
/// by [`DaeTranscode`] rather than by refusing to stream.
pub(crate) fn dae_plan(
    c_type: SqlSmallInt,
    sql_type: SqlSmallInt,
    udt_names: Option<&UdtNames>,
) -> Result<DaePlan, ParamBuildError> {
    if !matches!(
        c_type,
        SQL_C_CHAR | SQL_C_WCHAR | SQL_C_BINARY | SQL_C_SS_VECTOR
    ) {
        return Err(ParamBuildError::UnsupportedCType(c_type));
    }
    sql_family(sql_type).ok_or(ParamBuildError::UnsupportedSqlType(sql_type))?;

    Ok(match sql_type {
        SQL_VARCHAR | SQL_LONGVARCHAR => DaePlan::Stream(StreamedSqlType::VarcharMax),
        SQL_WVARCHAR | SQL_WLONGVARCHAR => DaePlan::Stream(StreamedSqlType::NVarcharMax),
        SQL_VARBINARY | SQL_LONGVARBINARY => DaePlan::Stream(StreamedSqlType::VarBinaryMax),
        SQL_SS_XML if is_supported_conversion(c_type, sql_type) => {
            DaePlan::Stream(StreamedSqlType::Xml)
        }
        SQL_SS_JSON if is_supported_conversion(c_type, sql_type) => {
            DaePlan::Stream(StreamedSqlType::Json)
        }
        SQL_SS_UDT if is_supported_conversion(c_type, sql_type) => {
            DaePlan::Stream(StreamedSqlType::Udt(udt_type_name(udt_names)?))
        }
        _ => DaePlan::Buffer,
    })
}

/// The `@params` declaration a streamed parameter is given, or `None` when
/// `ColumnSize` names the `max` spelling and the declaration the streamed type
/// already carries is right.
///
/// The value body stays PLP-framed even for a legacy LOB declaration, matching
/// msodbcsql's PutParamData substitution independently of LongAsMax.
pub(crate) fn dae_streamed_declaration(
    sql_type: SqlSmallInt,
    column_size: usize,
    long_as_max: bool,
) -> Result<Option<SqlType>, ParamBuildError> {
    Ok(match sql_type {
        SQL_VARCHAR => variable_length(column_size, SQL_PREC_BIGCHARBINARY)
            .map(|length| SqlType::Varchar(None, length)),
        SQL_WVARCHAR => variable_length(column_size, SQL_PREC_NCHAR)
            .map(|length| SqlType::NVarchar(None, length)),
        SQL_VARBINARY => variable_length(column_size, SQL_PREC_BIGCHARBINARY)
            .map(|length| SqlType::VarBinary(None, length)),
        SQL_LONGVARCHAR => (!long_as_max).then_some(SqlType::Text(None)),
        SQL_WLONGVARCHAR => (!long_as_max).then_some(SqlType::NText(None)),
        SQL_LONGVARBINARY => (!long_as_max).then_some(SqlType::Image(None)),
        SQL_SS_XML | SQL_SS_JSON | SQL_SS_UDT => None,
        other => return Err(ParamBuildError::UnsupportedSqlType(other)),
    })
}

/// The encoding of the application buffer feeding a streamed parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaeSource {
    /// Bytes with no character structure.
    Raw,
    /// `SQL_C_CHAR`, read as UTF-8 (see [`AppText`]).
    Utf8,
    /// `SQL_C_WCHAR`, UTF-16LE.
    Utf16,
}

/// The encoding the streamed chunks have to arrive in on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaeTarget {
    /// `varbinary(max)`: no re-encoding.
    Raw,
    /// `nvarchar(max)`: UTF-16LE, fixed by the type.
    Utf16,
    /// `varchar(max)`: the database collation's code page, applied by
    /// [`encode_narrow`] so an unmappable LCID falls back the same way the
    /// materialized path's does.
    Narrow(SqlCollation),
}

/// Converts one streamed chunk from the application's encoding into the wire's.
///
/// `write_streamed_chunk` writes bytes verbatim, so a narrow target's code page
/// has to be applied here - streaming a `SQL_C_CHAR` buffer straight into a
/// single-byte collation is what made `caf\u{e9}` arrive as two characters. This
/// is the same job msodbcsql gives `ConvertLongData` (`odbc/sqlccnvt.cpp:841`),
/// which likewise transcodes each chunk before pushing it (AB#47590).
#[derive(Debug, Clone, Copy)]
pub(crate) struct DaeTranscode {
    source: DaeSource,
    target: DaeTarget,
    validate_passthrough: bool,
}

impl DaeTranscode {
    /// The conversion a streamed parameter needs, given the connection's
    /// collation. A UTF-8 collation needs no re-encoding for a narrow target
    /// beyond the decode the source already implies.
    pub(crate) fn new(c_type: SqlSmallInt, sql_type: SqlSmallInt, collation: SqlCollation) -> Self {
        let source = match c_type {
            SQL_C_WCHAR => DaeSource::Utf16,
            SQL_C_CHAR if sql_type == SQL_SS_JSON => DaeSource::Raw,
            SQL_C_CHAR => DaeSource::Utf8,
            _ => DaeSource::Raw,
        };
        let target = match sql_family(sql_type) {
            Some(SqlFamily::Xml) => DaeTarget::Utf16,
            Some(SqlFamily::Character) if is_wide_character_sql_type(sql_type) => DaeTarget::Utf16,
            Some(SqlFamily::Character) => DaeTarget::Narrow(collation),
            _ => DaeTarget::Raw,
        };
        Self {
            source,
            target,
            validate_passthrough: false,
        }
    }

    pub(crate) fn with_passthrough_validation(mut self) -> Self {
        self.validate_passthrough = true;
        self
    }

    /// `true` when the buffer's bytes are already the wire's bytes, so a chunk
    /// can be written without being copied or carried.
    pub(crate) fn is_passthrough(&self) -> bool {
        match (self.source, self.target) {
            (DaeSource::Raw, _) => true,
            (DaeSource::Utf16, DaeTarget::Utf16) => true,
            // A UTF-8 collation wants exactly the bytes `SQL_C_CHAR` already
            // holds.
            (DaeSource::Utf8, DaeTarget::Narrow(collation)) => collation.utf8(),
            _ => false,
        }
    }

    /// Converts everything in `chunk` that completes a character, moving a
    /// trailing partial one into `carry` for the next call.
    ///
    /// [`DaeChunk::had_loss`] reports a character the narrow target's collation
    /// could not represent. The caller must surface that itself: a streamed
    /// chunk goes straight to the wire, so there is no later message-level flag
    /// to carry it the way the materialized path has (AB#47598).
    pub(crate) fn push(&self, carry: &mut Vec<u8>, chunk: &[u8]) -> DaeChunk {
        if self.is_passthrough() && !self.validate_passthrough {
            return DaeChunk::exact(chunk.to_vec());
        }

        let mut buf = std::mem::take(carry);
        buf.extend_from_slice(chunk);
        let split = buf.len() - self.incomplete_tail(&buf);
        carry.extend_from_slice(&buf[split..]);
        self.encode(&self.decode(&buf[..split]))
    }

    /// Converts what a value ended part-way through. The bytes cannot be
    /// completed, so they decode lossily, as the materialized path would.
    ///
    /// Reports loss as [`Self::push`] does.
    pub(crate) fn finish(&self, carry: &[u8]) -> DaeChunk {
        if carry.is_empty() {
            return DaeChunk::exact(Vec::new());
        }
        self.encode(&self.decode(carry))
    }

    /// How many trailing bytes begin a character that is not finished yet.
    fn incomplete_tail(&self, buf: &[u8]) -> usize {
        match self.source {
            DaeSource::Raw => 0,
            DaeSource::Utf8 => incomplete_utf8_tail(buf),
            DaeSource::Utf16 => incomplete_utf16_tail(buf),
        }
    }

    fn decode(&self, bytes: &[u8]) -> String {
        match self.source {
            DaeSource::Utf16 => decode_utf16le(bytes),
            _ => String::from_utf8_lossy(bytes).into_owned(),
        }
    }

    fn encode(&self, text: &str) -> DaeChunk {
        match self.target {
            DaeTarget::Utf16 => {
                DaeChunk::exact(text.encode_utf16().flat_map(u16::to_le_bytes).collect())
            }
            // The same helper the materialized `sql_variant` path uses, so an
            // unmappable character is substituted identically on both. The
            // unmapped-collation fallback is *not* identical to
            // `serialize_string`'s narrow arm, which keeps a Latin-1 mapping
            // where this defaults to Windows-1252 (parity-deviations entry 24).
            DaeTarget::Narrow(collation) => {
                let encoded = encode_narrow(text, collation);
                DaeChunk {
                    bytes: encoded.bytes,
                    had_loss: encoded.had_loss,
                }
            }
            DaeTarget::Raw => DaeChunk::exact(text.as_bytes().to_vec()),
        }
    }
}

/// One converted data-at-execution chunk, ready for the wire.
pub(crate) struct DaeChunk {
    /// Converted bytes.
    pub(crate) bytes: Vec<u8>,
    /// `true` when a character had no representation in the narrow target's
    /// code page and was substituted. Surfaced as SQLSTATE `01000` under
    /// `SQL_COPT_SS_WARN_ON_CP_ERROR`.
    pub(crate) had_loss: bool,
}

impl DaeChunk {
    /// Bytes that needed no substitution.
    fn exact(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            had_loss: false,
        }
    }
}

/// Length of the trailing bytes of `buf` that begin a UTF-8 sequence which is
/// not finished yet. A sequence is at most four bytes, so only the last three
/// can be partial.
fn incomplete_utf8_tail(buf: &[u8]) -> usize {
    for back in 1..=3.min(buf.len()) {
        let byte = buf[buf.len() - back];
        if byte < 0x80 {
            // ASCII: a complete sequence on its own.
            return 0;
        }
        let needed = match byte {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            0x80..=0xBF => continue,
            _ => return 0,
        };
        let suffix = &buf[buf.len() - back..];
        if !suffix[1..]
            .iter()
            .all(|continuation| matches!(continuation, 0x80..=0xBF))
        {
            return 0;
        }
        if let Some(first_continuation) = suffix.get(1)
            && ((byte == 0xE0 && *first_continuation < 0xA0)
                || (byte == 0xED && *first_continuation > 0x9F)
                || (byte == 0xF0 && *first_continuation < 0x90)
                || (byte == 0xF4 && *first_continuation > 0x8F))
        {
            return 0;
        }
        return if back < needed { back } else { 0 };
    }
    0
}

/// Length of the trailing bytes of `buf` that begin a UTF-16LE character which
/// is not finished yet: half a code unit, and a high surrogate still waiting for
/// its low half.
pub(crate) fn incomplete_utf16_tail(buf: &[u8]) -> usize {
    let odd = buf.len() % 2;
    let units_end = buf.len() - odd;
    if units_end >= 2 {
        let last = u16::from_le_bytes([buf[units_end - 2], buf[units_end - 1]]);
        if (0xD800..0xDC00).contains(&last) {
            return odd + 2;
        }
    }
    odd
}

/// The SQL-side axis of the conversion matrix.
///
/// [`AppValue`] is the C buffer normalised per family; `SqlFamily` picks the
/// converter that owns the target rules. A cross-family pairing is an adapter
/// between those canonical values - never a new per-pair conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlFamily {
    Integer,
    Character,
    Binary,
    Bit,
    Float,
    Decimal,
    Guid,
    DateTime,
    /// `xml` takes the same UTF-16 payload as the wide character types but
    /// declares its own wire type, so it cannot ride the character converter.
    Xml,
    Json,
    /// `sql_variant` wraps whatever the application supplied; the declaration is
    /// the inner type's, not a `sql_variant` of its own.
    Variant,
    /// A CLR UDT takes opaque bytes; its identity comes from the descriptor
    /// rather than from the value.
    Udt,
    Vector,
}

/// `None` for a SQL type no builder covers yet, which the bind-time matrix has
/// already rejected.
fn sql_family(sql_type: SqlSmallInt) -> Option<SqlFamily> {
    match sql_type {
        SQL_TINYINT | SQL_SMALLINT | SQL_INTEGER | SQL_BIGINT => Some(SqlFamily::Integer),
        SQL_CHAR | SQL_VARCHAR | SQL_LONGVARCHAR | SQL_WCHAR | SQL_WVARCHAR | SQL_WLONGVARCHAR => {
            Some(SqlFamily::Character)
        }
        SQL_BINARY | SQL_VARBINARY | SQL_LONGVARBINARY => Some(SqlFamily::Binary),
        SQL_BIT => Some(SqlFamily::Bit),
        SQL_REAL | SQL_FLOAT | SQL_DOUBLE => Some(SqlFamily::Float),
        SQL_DECIMAL | SQL_NUMERIC => Some(SqlFamily::Decimal),
        SQL_GUID => Some(SqlFamily::Guid),
        SQL_TYPE_DATE
        | SQL_TYPE_TIME
        | SQL_TYPE_TIMESTAMP
        | SQL_SS_TIME2
        | SQL_SS_TIMESTAMPOFFSET => Some(SqlFamily::DateTime),
        SQL_SS_XML => Some(SqlFamily::Xml),
        SQL_SS_JSON => Some(SqlFamily::Json),
        SQL_SS_VARIANT => Some(SqlFamily::Variant),
        SQL_SS_UDT => Some(SqlFamily::Udt),
        SQL_SS_VECTOR => Some(SqlFamily::Vector),
        _ => None,
    }
}

/// Native JSON text conversion. Syntax validation belongs to SQL Server.
fn json_input_text(value: AppValue, encoding: ClientEncoding) -> Result<Vec<u8>, ParamBuildError> {
    let text = match value {
        AppValue::WideText(bytes) => decode_utf16le(&bytes),
        AppValue::NarrowText(bytes) => {
            if encoding
                .prefix_len(&bytes, bytes.len())
                .map_err(ParamBuildError::Value)?
                != bytes.len()
            {
                return Err(ParamBuildError::Value(ConvError::InvalidCharacterValue));
            }
            encoding
                .decode(&bytes)
                .map_err(ParamBuildError::Value)?
                .into_owned()
        }
        _ => return Err(ParamBuildError::ConversionNotImplemented),
    };
    Ok(text.into_bytes())
}

fn json_tvp_input_text(
    value: AppValue,
    encoding: ClientEncoding,
) -> Result<SqlString, ParamBuildError> {
    let to_utf16 = |text: &str| {
        SqlString::new(
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            EncodingType::Utf16,
        )
    };
    match value {
        AppValue::WideText(mut bytes) => {
            bytes.truncate(bytes.len() & !1);
            Ok(SqlString::new(bytes, EncodingType::Utf16))
        }
        AppValue::NarrowText(bytes) => encoding
            .decode_lossy(&bytes)
            .map(|text| to_utf16(&text))
            .map_err(ParamBuildError::Value),
        AppValue::Binary(bytes) => ClientEncoding::UTF8
            .decode(&bytes)
            .map(|text| to_utf16(&text))
            .map_err(ParamBuildError::Value),
        _ => Err(ParamBuildError::ConversionNotImplemented),
    }
}

/// Application text in the encoding its C type dictates.
///
/// The narrow buffer is taken as UTF-8 because the only supported consumer is
/// mssql-python, which is UTF-8 native. msodbcsql instead reads it in the client
/// code page (`GetACP()` on Windows, `nl_langinfo(CODESET)` elsewhere -
/// `odbc/sqlcprot.h:2830`, `Common/include/Localization.hpp:742`), so the two
/// agree on a UTF-8 locale and differ on a default Windows one. The ODBC spec
/// fixes no encoding for `SQL_C_CHAR`. Client code page support is AB#47565.
enum AppText {
    Utf8(Vec<u8>),
    /// UTF-16LE bytes, not code units.
    Utf16(Vec<u8>),
}

impl AppText {
    /// Decodes to a `String` for the converters that parse text rather than
    /// ship it. Lossy for the same reason [`AppText::transcode`] is: malformed
    /// input has no msodbcsql behaviour to copy, since its narrow decode is out
    /// of this source tree (AB#47565).
    fn into_string(self) -> String {
        match self {
            Self::Utf8(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Self::Utf16(bytes) => decode_utf16le(&bytes),
        }
    }

    /// Re-encodes into the target family's encoding.
    fn transcode(self, wide_target: bool) -> Self {
        match (self, wide_target) {
            (Self::Utf16(bytes), true) => Self::Utf16(bytes),
            (Self::Utf8(bytes), false) => {
                // `SqlString`'s UTF-8 decode now replaces invalid sequences too,
                // so this repair is redundant; AB#47576 removes it with the other
                // narrow-text copies. Valid input keeps its allocation to the wire.
                match String::from_utf8(bytes) {
                    Ok(text) => Self::Utf8(text.into_bytes()),
                    Err(e) => Self::Utf8(
                        String::from_utf8_lossy(e.as_bytes())
                            .into_owned()
                            .into_bytes(),
                    ),
                }
            }
            (Self::Utf8(bytes), true) => Self::Utf16(
                String::from_utf8_lossy(&bytes)
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            ),
            (Self::Utf16(bytes), false) => Self::Utf8(utf16le_into_utf8(bytes)),
        }
    }

    fn into_sql_string(self) -> SqlString {
        match self {
            Self::Utf8(bytes) => SqlString::new(bytes, EncodingType::Utf8),
            Self::Utf16(bytes) => SqlString::new(bytes, EncodingType::Utf16),
        }
    }

    /// Length in the units the declared length is compared against: UTF-16
    /// units, whatever the source encoding and whatever family it lands in.
    ///
    /// msodbcsql measures a wide source that way even for a narrow target
    /// (`sqlcfunc.cpp:2946`, "Assumption: 1 WCHAR converts to 1 byte") rather
    /// than encoding to find out. Applying the same unit to a narrow source is
    /// what keeps the two C types agreeing on one value - counting its UTF-8
    /// bytes instead would reject `caf\u{e9}` from a `varchar(4)` that
    /// `SQL_C_WCHAR` is allowed to fill.
    fn len_in_utf16_units(&self) -> usize {
        match self {
            Self::Utf16(bytes) => bytes.len() / size_of::<u16>(),
            // `from_utf8_lossy` borrows on the valid path, so this allocates
            // only to repair malformed input.
            Self::Utf8(bytes) => String::from_utf8_lossy(bytes).encode_utf16().count(),
        }
    }
}

/// UTF-16LE to UTF-8 for a narrow target, as [`decode_utf16le`] does.
///
/// ASCII is compacted in place instead: each unit's low byte is then its own
/// UTF-8 encoding, so the buffer `read_wchar_bytes` already allocated becomes
/// the result. Decoding builds a second buffer a character at a time, which
/// dominated the conversion of a short ASCII parameter (AB#52238). An odd
/// trailing byte is dropped either way.
///
/// Compaction runs in the same pass as the ASCII check, so text that turns
/// non-ASCII late decodes only its remainder rather than walking the prefix
/// twice. No surrogate pair spans the split: the unit before it is ASCII.
fn utf16le_into_utf8(mut bytes: Vec<u8>) -> Vec<u8> {
    let units = bytes.len() / 2;
    for unit in 0..units {
        let (low, high) = (bytes[2 * unit], bytes[2 * unit + 1]);
        if high != 0 || !low.is_ascii() {
            let mut text = String::with_capacity(bytes.len());
            text.extend(bytes[..unit].iter().map(|&ascii| char::from(ascii)));
            text.extend(utf16le_chars(&bytes[2 * unit..]));
            return text.into_bytes();
        }
        bytes[unit] = low;
    }
    bytes.truncate(units);
    bytes
}

/// Lossy UTF-16LE decode. An odd trailing byte is dropped: `read_wchar_bytes`
/// already floors the length to whole units, so this only guards a caller that
/// bypasses it.
fn decode_utf16le(bytes: &[u8]) -> String {
    utf16le_chars(bytes).collect()
}

fn utf16le_chars(bytes: &[u8]) -> impl Iterator<Item = char> + '_ {
    char::decode_utf16(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair)),
    )
    .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
}

/// Emits the character `SqlType` named by `ParameterType`, transcoding when the
/// C type and the target are of different families.
///
/// `ColumnSize` is a character count for every character SQL type, per the ODBC
/// "Column Size" appendix.
fn convert_character_sql(
    sql_type: SqlSmallInt,
    column_size: usize,
    text: AppText,
) -> Result<SqlType, ParamBuildError> {
    let wide = is_wide_character_sql_type(sql_type);
    let max_length = character_max_length(sql_type);

    // The declared length for the T-SQL type, and the bound truncation is
    // measured against. They differ only for `text`/`ntext`, which carry no
    // declared length but are still bounded by `ColumnSize`
    // (`sqlcfunc.cpp:2898`); only the `max` types are unbounded.
    let (declared, limit) = match sql_type {
        SQL_CHAR | SQL_WCHAR => {
            let length = fixed_length(column_size, max_length)?;
            (Some(length), Some(usize::from(length)))
        }
        SQL_VARCHAR | SQL_WVARCHAR => {
            let declared = variable_length(column_size, max_length);
            (declared, declared.map(usize::from))
        }
        SQL_LONGVARCHAR => (None, Some(column_size.min(SQL_PREC_TEXTIMAGE))),
        SQL_WLONGVARCHAR => (None, Some(column_size.min(SQL_PREC_NTEXT))),
        other => return Err(ParamBuildError::UnsupportedSqlType(other)),
    };

    // Fit before transcoding: the limit counts source units, not the encoded
    // result - see [`trim_blank_overflow`].
    let text = match limit {
        Some(limit) => trim_blank_overflow(text, limit)?,
        None => text,
    };
    let value = Some(text.transcode(wide).into_sql_string());

    Ok(match (sql_type, declared) {
        (SQL_CHAR, Some(length)) => SqlType::Char(value, length),
        (SQL_WCHAR, Some(length)) => SqlType::NChar(value, length),
        (SQL_VARCHAR, Some(length)) => SqlType::Varchar(value, length),
        (SQL_VARCHAR, None) => SqlType::VarcharMax(value),
        (SQL_WVARCHAR, Some(length)) => SqlType::NVarchar(value, length),
        (SQL_WVARCHAR, None) => SqlType::NVarcharMax(value),
        (SQL_LONGVARCHAR, _) => SqlType::Text(value),
        (SQL_WLONGVARCHAR, _) => SqlType::NText(value),
        // Unreachable: the match above already rejected everything else.
        (other, _) => return Err(ParamBuildError::UnsupportedSqlType(other)),
    })
}

/// Trims `text` to `limit` UTF-16 units, or reports `22001`.
///
/// Wide targets are bounded in these units. Narrow targets also pass through
/// this early check, then the RPC layer applies their exact collation-byte
/// bound once the live database collation is available.
///
/// Overflowing *blanks* are dropped silently, anything else is `22001` -
/// msodbcsql checks the overflow with `CheckTrailingChars` first
/// (`sqlcfunc.cpp:2957`), and inbound truncation is an error unlike the benign
/// outbound `01004`.
///
/// TODO: msodbcsql's narrow-to-wide arm never reaches this logic - its walk
/// tests `cchDest > cchMax` before incrementing and `break`s past the trim
/// (`sqlcfunc.cpp:2926`), so one character of overflow escapes and overflowing
/// blanks survive. Deliberately not replicated.
fn trim_blank_overflow(text: AppText, limit: usize) -> Result<AppText, ParamBuildError> {
    const BLANK_UTF16: [u8; 2] = [b' ', 0];

    // A UTF-8 buffer never yields more UTF-16 units than it has bytes, so fitting
    // by byte count settles it without the walk - msodbcsql short-circuits the
    // same way at `sqlcfunc.cpp:2917`.
    if let AppText::Utf8(bytes) = &text
        && bytes.len() <= limit
    {
        return Ok(text);
    }

    let overflow = text.len_in_utf16_units().saturating_sub(limit);
    if overflow == 0 {
        return Ok(text);
    }

    // Only trailing blanks may be dropped, and a blank is one unit in both
    // encodings, so the overflow maps 1:1 onto trailing source units. That also
    // makes `overflow` usable as a byte count on the UTF-8 arm below: `b' '`
    // never occurs as a continuation byte, so an all-blank tail is that many
    // whole characters and the cut lands on a boundary.
    Ok(match text {
        AppText::Utf8(mut bytes) => {
            let keep = bytes.len().saturating_sub(overflow);
            if bytes[keep..].iter().any(|b| *b != b' ') {
                return Err(ParamBuildError::StringTruncation);
            }
            bytes.truncate(keep);
            AppText::Utf8(bytes)
        }
        AppText::Utf16(mut bytes) => {
            let keep = bytes.len().saturating_sub(overflow * size_of::<u16>());
            if bytes[keep..]
                .as_chunks::<{ size_of::<u16>() }>()
                .0
                .iter()
                .any(|unit| *unit != BLANK_UTF16)
            {
                return Err(ParamBuildError::StringTruncation);
            }
            bytes.truncate(keep);
            AppText::Utf16(bytes)
        }
    })
}

/// Emits the binary `SqlType` named by `ParameterType` and `ColumnSize`.
///
/// `ColumnSize` is a byte count here, where the character path counts characters.
fn convert_binary_sql(
    sql_type: SqlSmallInt,
    column_size: usize,
    bytes: Vec<u8>,
) -> Result<SqlType, ParamBuildError> {
    // `image` carries no declared length but is still bounded by `ColumnSize`,
    // exactly as `text`/`ntext` are; only `varbinary(max)` is unbounded.
    let (declared, limit) = match sql_type {
        SQL_BINARY => {
            let length = fixed_length(column_size, SQL_PREC_BIGCHARBINARY)?;
            (Some(length), Some(usize::from(length)))
        }
        SQL_VARBINARY => {
            let declared = variable_length(column_size, SQL_PREC_BIGCHARBINARY);
            (declared, declared.map(usize::from))
        }
        SQL_LONGVARBINARY => (None, Some(column_size.min(SQL_PREC_TEXTIMAGE))),
        other => return Err(ParamBuildError::UnsupportedSqlType(other)),
    };

    let bytes = match limit {
        Some(limit) => trim_zero_overflow(bytes, limit)?,
        None => bytes,
    };

    Ok(match (sql_type, declared) {
        (SQL_BINARY, Some(length)) => SqlType::Binary(Some(bytes), length),
        (SQL_VARBINARY, Some(length)) => SqlType::VarBinary(Some(bytes), length),
        (SQL_VARBINARY, None) => SqlType::VarBinaryMax(Some(bytes)),
        (SQL_LONGVARBINARY, _) => SqlType::Image(Some(bytes)),
        // Unreachable: the match above already rejected everything else.
        (other, _) => return Err(ParamBuildError::UnsupportedSqlType(other)),
    })
}

/// Trims `bytes` to `limit` when the overflow is entirely *zeros*, or reports
/// `22001`.
///
/// The character sibling is [`trim_blank_overflow`]; this is
/// `CheckTrailingZeros` (`sqlccnvt.cpp:8690`) driving the binary arm at
/// `sqlcfunc.cpp:2611`, where that one is `CheckTrailingChars` with a blank.
/// A partially zero overflow is `22001` in both: the scan stops at the first
/// byte that is not padding, wherever it sits.
///
/// Unlike the character sibling this count is **exact** - `ColumnSize` bounds
/// bytes and bytes are what reach the wire, so there is no collation to
/// approximate and no registered deviation to carry.
fn trim_zero_overflow(mut bytes: Vec<u8>, limit: usize) -> Result<Vec<u8>, ParamBuildError> {
    if bytes.len() <= limit {
        return Ok(bytes);
    }
    if bytes[limit..].iter().any(|b| *b != 0) {
        return Err(ParamBuildError::StringTruncation);
    }
    bytes.truncate(limit);
    Ok(bytes)
}

/// Emits the integer `SqlType` named by `ParameterType`, not by the C type, so
/// `@P1` is declared as the application asked. A value outside the target's
/// range is `22003` rather than a silently wrapped wire value.
fn convert_integer_sql(sql_type: SqlSmallInt, v: i128) -> Result<SqlType, ParamBuildError> {
    Ok(match sql_type {
        SQL_TINYINT => {
            SqlType::TinyInt(Some(narrow_i128::<u8>(v).map_err(ParamBuildError::Value)?))
        }
        SQL_SMALLINT => {
            SqlType::SmallInt(Some(narrow_i128::<i16>(v).map_err(ParamBuildError::Value)?))
        }
        SQL_INTEGER => SqlType::Int(Some(narrow_i128::<i32>(v).map_err(ParamBuildError::Value)?)),
        SQL_BIGINT => SqlType::BigInt(Some(narrow_i128::<i64>(v).map_err(ParamBuildError::Value)?)),
        other => return Err(ParamBuildError::UnsupportedSqlType(other)),
    })
}

/// Formats an integer source for the character converter.
///
/// `read_param_value` applied each C type's own signedness while widening, so
/// there is no per-C-type arm here. Radix 10 matches `ConvertToChar`
/// (`sqlccnvt.cpp:1634`).
fn integer_as_text(v: i128) -> AppText {
    AppText::Utf8(v.to_string().into_bytes())
}

/// Parses a character source for the integer converter.
///
/// Neither end is a float type - the fraction lives in the text, as in `"12.7"`
/// into an `int`. Two rules, both msodbcsql's:
///
/// - Discarding a non-zero fraction is an error (`22001`) here, where fetch only
///   warns (`01S07`): `ParamToSQLType` rewrites it for a non-2.x application
///   (`sqlcfunc.cpp:3348`).
/// - Overflow outranks it, so a value doing both reports `22003` - msodbcsql
///   narrows before that rewrite runs, which is why the order below is narrow,
///   then check the fraction.
fn integer_from_text(sql_type: SqlSmallInt, text: AppText) -> Result<SqlType, ParamBuildError> {
    // Borrowed so a valid narrow buffer - the ordinary case - is parsed in
    // place; `from_utf8_lossy` allocates only to repair malformed input.
    let decoded: Cow<'_, str> = match &text {
        AppText::Utf8(bytes) => String::from_utf8_lossy(bytes),
        AppText::Utf16(bytes) => Cow::Owned(decode_utf16le(bytes)),
    };
    let (v, fraction_dropped) = parse_numeric_text(&decoded)
        .map_err(ParamBuildError::Value)?
        .to_i128_truncating()
        .ok_or(ParamBuildError::Value(ConvError::OutOfRange))?;
    let value = convert_integer_sql(sql_type, v)?;
    if fraction_dropped {
        return Err(ParamBuildError::StringTruncation);
    }
    Ok(value)
}

/// A TDS value plus the precision/scale the RPC layer must use for both the
/// `@P1 <type>` declaration and the wire `TYPE_INFO`.
type TypedValue = (SqlType, Option<RpcTypeMetadata>);

/// Largest fractional-seconds scale of `time`/`datetime2`/`datetimeoffset`.
const MAX_DATETIME_SCALE: u8 = 7;

/// Narrows to the declared float width. The `real` range check is
/// [`narrow_f64_to_f32`], shared with the fetch direction because msodbcsql
/// applies one arm to both.
fn convert_float_sql(sql_type: SqlSmallInt, v: f64) -> Result<SqlType, ParamBuildError> {
    Ok(match sql_type {
        SQL_REAL => SqlType::Real(Some(narrow_f64_to_f32(v).map_err(ParamBuildError::Value)?)),
        _ => SqlType::Float(Some(v)),
    })
}

/// Widens a `SQL_C_FLOAT` source, which no `real` range check applies to
/// because nothing narrows.
///
/// Measured on retail 18.6.2.1: `SQL_C_FLOAT` -> `SQL_REAL` at `1e-40` binds,
/// executes and arrives as `9.99995e-41`, while the same value from
/// `SQL_C_DOUBLE` is `22003` (`ADoubleOutsideTheRealRangeIs22003`). So the
/// underflow rule keys off the source width, not the value.
fn convert_real_sql(sql_type: SqlSmallInt, v: f32) -> SqlType {
    match sql_type {
        SQL_REAL => SqlType::Real(Some(v)),
        _ => SqlType::Float(Some(f64::from(v))),
    }
}

/// `SQLGUID` is little-endian in its first three fields and big-endian in the
/// last, which is exactly `Uuid::from_fields`. The fetch direction takes the
/// same layout apart in `convert_guid_c`.
fn guid_to_uuid(g: SqlGuid) -> Uuid {
    Uuid::from_fields(g.data1, g.data2, g.data3, &g.data4)
}

/// Wraps a converted value as `sql_variant`.
fn variant_of(inner: SqlType) -> SqlType {
    SqlType::Variant(Box::new(inner))
}

/// The non-`max` ceiling on a character SQL type's declared length.
fn character_max_length(sql_type: SqlSmallInt) -> usize {
    if is_wide_character_sql_type(sql_type) {
        SQL_PREC_NCHAR
    } else {
        SQL_PREC_BIGCHARBINARY
    }
}

/// `sql_variant` cannot hold a `max` type (server error 529), so a `ColumnSize`
/// of 0 - which means `max` everywhere else - is instead read as "unstated" and
/// declared at the target's own non-`max` ceiling. A `ColumnSize` past that
/// ceiling is clamped rather than passed through, because [`variable_length`]
/// answers `None` above its bound and `None` is the `max` spelling.
///
/// The ceiling comes from [`character_max_length`], the one
/// [`convert_character_sql`] applies, so the two cannot drift apart and put
/// `max` back inside a variant. A `SQL_VARBINARY` target takes the narrow
/// branch of that helper, which is also `varbinary`'s own non-`max` bound.
///
/// Measured on retail 18.6.2.1 at representative sizes through 100000: a wide
/// variant binding executes without landing on a `max` inner type.
fn variant_column_size(column_size: usize, sql_type: SqlSmallInt) -> usize {
    let max_length = character_max_length(sql_type);
    if column_size == 0 || column_size > max_length {
        max_length
    } else {
        column_size
    }
}

/// Builds `decimal`/`numeric` from a character buffer using the shared literal
/// parser, but rejects exponent underflow on every platform.
///
/// Unlike `DecimalParts::from_string`, an excess input scale alone is not an
/// error. `ConvertToNumeric` calls `stringtonumeric` (`sqlccnvt.cpp:7101`), which
/// strips insignificant fractional zeros via `FindSigNumber` (:8389, :7995-8008)
/// before reporting `CVT_FRACT_TRUNC` for excess scale (:8433-8437).
/// `ParamToSQLType` maps that warning to `22001` for ODBC 3.x character input
/// (`sqlcfunc.cpp:3350-3370`).
fn decimal_from_text(param: &BoundParam, text: AppText) -> Result<TypedValue, ParamBuildError> {
    let metadata = decimal_metadata(param.column_size, param.decimal_digits)?;
    let (precision, scale) = (metadata.precision.unwrap_or(0), metadata.scale.unwrap_or(0));
    let parsed = parse_numeric_text_with_policy(&text.into_string(), UnderflowPolicy::Reject)
        .map_err(ParamBuildError::Value)?;
    let (mantissa, source_scale) = match parsed {
        NumericSource::Int(v) => (v, 0u32),
        NumericSource::Scaled { mantissa, scale } => (mantissa, scale),
        NumericSource::WideDecimal {
            approx,
            fractional_precision,
            ..
        } => {
            if fractional_precision > u32::from(scale) {
                return Err(ParamBuildError::StringTruncation);
            }
            let value = DecimalParts::from_f64(approx, precision, scale)
                .map_err(|_| ParamBuildError::Value(ConvError::OutOfRange))?;
            return Ok((decimal_of(param.sql_type, value), Some(metadata)));
        }
        // Our parser represents exponent literals as f64. The reference uses
        // ConvertToNumeric/stringtonumeric (sqlccnvt.cpp:7101), not the integer
        // target's CharToDouble path (:5118). This existing approximation rounds
        // excess fractional digits instead of reporting 22001 as plain literals
        // do. That spelling-dependent behavior is outside this underflow fix.
        NumericSource::Float(approx) => {
            let value = DecimalParts::from_f64(approx, precision, scale)
                .map_err(|_| ParamBuildError::Value(ConvError::OutOfRange))?;
            return Ok((decimal_of(param.sql_type, value), Some(metadata)));
        }
    };

    // Keep the existing Rust truncation-before-overflow ordering, not a parity claim.
    // ParamToSQLType rewrites fractional truncation to 22001 for ODBC 3.x
    // character input, but not SQL_C_NUMERIC (sqlcfunc.cpp:3350-3370), hence
    // decimal_from_numeric does not use this character-only early return.
    let (scaled, outcome) = rescale_mantissa(mantissa, i64::from(source_scale), scale)?;
    if outcome == ConvOk::Truncated {
        return Err(ParamBuildError::StringTruncation);
    }
    let value = decimal_from_magnitude(scaled, precision, scale)?;
    Ok((decimal_of(param.sql_type, value), Some(metadata)))
}

fn numeric_apd_matches_ipd(param: &BoundParam) -> bool {
    matches!(param.sql_type, SQL_NUMERIC | SQL_DECIMAL)
        && usize::try_from(param.app_precision) == Ok(param.column_size)
        && param.app_scale == param.decimal_digits
}

/// msodbcsql writes the APD precision and scale into the application's
/// `SQL_NUMERIC_STRUCT` whenever it converts one (`sqlcfunc.cpp:3165-3176`).
/// A later execution that takes the fast path then forwards those fields, so
/// skipping the write would send a different value.
///
/// Not gated on the IPD type: retail writes for every IPD outside
/// NUMERIC/DECIMAL too (`sqlcfunc.cpp:3168`), before conversion, so a target
/// this driver cannot yet convert to still gets the write.
///
/// # Safety
/// `param` must address the application's own buffer under the
/// `SQLBindParameter` contract - never a driver-owned copy such as the
/// data-at-execution staging buffer.
pub(crate) unsafe fn stamp_numeric_apd(param: &BoundParam) {
    if param.c_type != SQL_C_NUMERIC
        || is_output_only(param.input_output_type)
        || numeric_apd_matches_ipd(param)
        || !matches!(unsafe { read_indicator(param) }, Ok(Indicator::Length(_)))
    {
        return;
    }
    let numeric = param.parameter_value_ptr.cast::<u8>();
    // `precision` and `scale` are the struct's first two bytes; truncating to
    // a byte matches retail's `(BYTE)` casts.
    unsafe {
        numeric.write(param.app_precision as u8);
        numeric.add(1).write(param.app_scale as u8);
    }
}

fn decimal_from_numeric(
    param: &BoundParam,
    source: SqlNumericStruct,
) -> Result<(TypedValue, ConvOk), ParamBuildError> {
    let magnitude = u128::from_le_bytes(source.val);
    // msodbcsql decides from the current APD and IPD values alone
    // (`sqlcfunc.cpp:3165-3176`). When they match, FastDescribeRPCParam
    // copies the struct whole, including its own precision and scale
    // (`sqlcmisc.cpp:7014`), and SQL Server converts it to the declared type.
    // Otherwise the APD precision/scale describe `val[]`, and execution has
    // already written them into the struct (`stamp_numeric_apd`). Measured on
    // Driver 18.6.2.1 (`SQL_DRIVER_VER` 18.06.0002): a bare `(38, 0)` bind of
    // `12.5` (embedded scale 1) into `decimal(38,0)` returns `13`, and a bare
    // bind of embedded `12.345` into `decimal(10,2)` returns `12345.00`.
    if numeric_apd_matches_ipd(param) {
        let metadata = RpcTypeMetadata {
            precision: Some(source.precision),
            scale: Some(source.scale as u8),
        };
        let value = DecimalParts::new(
            source.sign != 0,
            source.precision,
            source.scale as u8,
            magnitude,
        );
        return Ok((
            (decimal_of(param.sql_type, value), Some(metadata)),
            ConvOk::Exact,
        ));
    }

    let metadata = decimal_metadata(param.column_size, param.decimal_digits)?;
    let (precision, scale) = (metadata.precision.unwrap_or(0), metadata.scale.unwrap_or(0));
    let magnitude =
        i128::try_from(magnitude).map_err(|_| ParamBuildError::Value(ConvError::OutOfRange))?;
    let mantissa = if source.sign == 0 {
        -magnitude
    } else {
        magnitude
    };
    let (scaled, outcome) = rescale_mantissa(mantissa, i64::from(param.app_scale), scale)?;
    let value = decimal_from_magnitude(scaled, precision, scale)?;
    Ok(((decimal_of(param.sql_type, value), Some(metadata)), outcome))
}

/// Rescales `mantissa` from `source_scale` to `target_scale`, reporting
/// [`ConvOk::Truncated`] when a scale-down drops a non-zero digit. Callers
/// decide what a truncated result means for their SQLSTATE: `decimal_from_text`
/// treats it as a hard `22001` before ever checking precision, while
/// `decimal_from_numeric` lets the precision check in [`decimal_from_magnitude`]
/// run regardless.
fn rescale_mantissa(
    mantissa: i128,
    source_scale: i64,
    target_scale: u8,
) -> Result<(i128, ConvOk), ParamBuildError> {
    let target_scale = i64::from(target_scale);
    let mut outcome = ConvOk::Exact;
    let scaled = if target_scale >= source_scale {
        let exponent = u32::try_from(target_scale - source_scale)
            .map_err(|_| ParamBuildError::Value(ConvError::OutOfRange))?;
        let factor = 10i128
            .checked_pow(exponent)
            .ok_or(ParamBuildError::Value(ConvError::OutOfRange))?;
        mantissa
            .checked_mul(factor)
            .ok_or(ParamBuildError::Value(ConvError::OutOfRange))?
    } else {
        // Dropping more than 38 digits leaves no representable divisor, but the
        // answer does not depend on one: a non-zero mantissa must have a
        // non-zero dropped digit, and a zero mantissa is exactly zero. Falling
        // back to `OutOfRange` here would report 22003 where every smaller
        // literal of the same shape reports 22001.
        let exponent = u32::try_from(source_scale - target_scale)
            .map_err(|_| ParamBuildError::Value(ConvError::OutOfRange))?;
        match 10i128.checked_pow(exponent) {
            Some(divisor) => {
                if mantissa % divisor != 0 {
                    outcome = ConvOk::Truncated;
                }
                mantissa / divisor
            }
            None if mantissa == 0 => 0,
            None => {
                outcome = ConvOk::Truncated;
                0
            }
        }
    };
    Ok((scaled, outcome))
}

/// The precision check has to run on the digit count, not on the mantissa
/// width: `decimal(3,0)` cannot hold 1000 even though the mantissa is tiny.
fn decimal_from_magnitude(
    scaled: i128,
    precision: u8,
    scale: u8,
) -> Result<DecimalParts, ParamBuildError> {
    let magnitude = scaled.unsigned_abs();
    if magnitude >= 10u128.pow(u32::from(precision)) {
        return Err(ParamBuildError::Value(ConvError::OutOfRange));
    }
    Ok(DecimalParts::new(scaled >= 0, precision, scale, magnitude))
}

fn decimal_of(sql_type: SqlSmallInt, value: DecimalParts) -> SqlType {
    if sql_type == SQL_NUMERIC {
        SqlType::Numeric(Some(value))
    } else {
        SqlType::Decimal(Some(value))
    }
}

/// Builds a date/time value from a character buffer, reusing the fetch
/// direction's literal parser so both directions accept the same forms.
///
/// [`convert_datetime_sql`]'s `22007` is remapped to `22018`: that state is for
/// a C *struct* naming no real instant, whereas a character source that cannot
/// become its target is a failed cast. msodbcsql agrees - every post-parse
/// failure in `ParseDateTime` is `CVT_CAST_ERROR`, which is `IDS_22_005`
/// (`sqlcprot.h:956`). `22008` passes through: a dropped component is an
/// overflow, not a parse failure.
fn datetime_from_text(param: &BoundParam, text: AppText) -> Result<TypedValue, ParamBuildError> {
    let mut parts = parse_datetime_literal(&text.into_string())
        .ok_or(ParamBuildError::Value(ConvError::InvalidCharacterValue))?;
    if parts.has_tz && param.sql_type != SQL_SS_TIMESTAMPOFFSET {
        parts = fold_offset_to_utc(parts)?;
    }
    convert_datetime_sql(param.sql_type, param.decimal_digits, parts).map_err(|e| match e {
        ParamBuildError::InvalidDateTime => {
            ParamBuildError::Value(ConvError::InvalidCharacterValue)
        }
        other => other,
    })
}

/// Rebases a parsed literal's offset onto UTC and clears it, as msodbcsql's
/// `ParseDateTime` does for every non-`datetimeoffset` target on the `TOSERVER`
/// direction (`sqlccnvt.cpp:4820-4849`). Keeping the local wall clock would
/// send a different instant than the caller wrote, with no diagnostic.
///
/// Only whole minutes move, so seconds and fraction are carried across rather
/// than rebuilt from a tick count, which would round away a sub-tick fraction
/// [`convert_datetime_sql`] must still reject as `22008`.
fn fold_offset_to_utc(p: DateTimeParts) -> Result<DateTimeParts, ParamBuildError> {
    let invalid = ParamBuildError::Value(ConvError::InvalidCharacterValue);
    // The parser admits an offset only alongside a date and a time.
    let days = days_since_0001_from_civil(p.year, p.month, p.day).ok_or(invalid)?;
    let offset_minutes = i64::from(p.tz_hour) * 60 + i64::from(p.tz_minute);
    let total_minutes = days * 1440 + i64::from(p.hour) * 60 + i64::from(p.minute) - offset_minutes;
    let utc_days = total_minutes.div_euclid(1440);
    if !(0..=MAX_DAYS_SINCE_0001).contains(&utc_days) {
        return Err(invalid);
    }
    let minute_of_day = total_minutes.rem_euclid(1440);
    let date = civil_from_days_since_0001(utc_days);
    Ok(DateTimeParts {
        year: date.year,
        month: date.month,
        day: date.day,
        hour: (minute_of_day / 60) as u16,
        minute: (minute_of_day % 60) as u16,
        tz_hour: 0,
        tz_minute: 0,
        has_tz: false,
        ..p
    })
}

/// Builds a date/time value from an application struct.
///
/// The struct carries no scale, so the wire scale comes from `DecimalDigits`,
/// exactly as it does for a typed NULL. A component the target cannot hold is
/// dropped silently when it is zero and is `22008` when it is not.
///
/// That state is **measured, not derived**. `ParamToSQLType` reads as though it
/// splits by target - `IDS_22_008` for the timestamp family and `IDS_22_001`
/// for everything else (`sqlcfunc.cpp:3357`) - but retail 18.6.2.1 answers
/// `22008` for `time`, `datetimeoffset` and `date` as well, so that reading is
/// incomplete. `ADroppedFractionIsAlways22008` pins all three on the compare leg.
fn convert_datetime_sql(
    sql_type: SqlSmallInt,
    decimal_digits: SqlSmallInt,
    p: DateTimeParts,
) -> Result<TypedValue, ParamBuildError> {
    let invalid = ParamBuildError::InvalidDateTime;
    let truncated = ParamBuildError::DateTimeFieldOverflow;
    let days = |p: &DateTimeParts| {
        p.has_date
            .then(|| days_since_0001_from_civil(p.year, p.month, p.day))
            .flatten()
            .ok_or(invalid)
    };
    // `SqlTime` counts 100 ns ticks despite its field name; the fetch direction
    // reads it the same way in `hms_from_ticks_100ns`.
    let ticks = |p: &DateTimeParts| -> Result<u64, ParamBuildError> {
        if !p.has_time {
            return Ok(0);
        }
        if p.hour > 23 || p.minute > 59 || p.second > 59 || p.fraction_ns > 999_999_999 {
            return Err(invalid);
        }
        if !p.fraction_ns.is_multiple_of(100) {
            return Err(truncated);
        }
        Ok(u64::from(p.hour) * 36_000_000_000
            + u64::from(p.minute) * 600_000_000
            + u64::from(p.second) * 10_000_000
            + u64::from(p.fraction_ns / 100))
    };

    match sql_type {
        SQL_TYPE_DATE => {
            // A character literal reaches this arm as of AB#47851: the matrix
            // now has `SQL_C_CHAR`/`SQL_C_WCHAR` -> `SQL_TYPE_DATE`, so
            // `2024-05-20 12:00:00` arrives here carrying a time and must be
            // rejected rather than silently truncated to the date. The state
            // is measured against retail on the compare leg
            // (`ACharLiteralStillObeysTheTargetRules`,
            // `FoldingAnOffsetCanMakeADateTargetOverflow`), not just asserted
            // here. Still no `SQL_C_TYPE_TIMESTAMP` -> `SQL_TYPE_DATE` row,
            // which msodbcsql accepts and this driver does not (AB#47790).
            if p.has_time && ((p.hour | p.minute | p.second) != 0 || p.fraction_ns != 0) {
                return Err(truncated);
            }
            let date = SqlDate::create(u32::try_from(days(&p)?).map_err(|_| invalid)?)
                .map_err(|_| invalid)?;
            Ok((SqlType::Date(Some(date)), None))
        }
        SQL_TYPE_TIME | SQL_SS_TIME2 => {
            if !p.has_time {
                return Err(invalid);
            }
            let (metadata, app_scale) = datetime_metadata(decimal_digits)?;
            let time = SqlTime {
                time_nanoseconds: reject_fraction_past_scale(ticks(&p)?, app_scale, truncated)?,
                scale: MAX_DATETIME_SCALE,
            };
            Ok((SqlType::Time(Some(time)), Some(metadata)))
        }
        SQL_TYPE_TIMESTAMP | SQL_SS_TIMESTAMPOFFSET => {
            let (metadata, app_scale) = datetime_metadata(decimal_digits)?;
            // The offset is validated before the fraction: msodbcsql checks it
            // after DateTime2FromTimestamp, where a truncated fraction is still
            // only a warning, so a value that is both over-precise and outside
            // the legal offset range answers 22007 rather than 22008.
            if sql_type == SQL_SS_TIMESTAMPOFFSET
                && !is_valid_timezone_offset(p.tz_hour, p.tz_minute)
            {
                return Err(invalid);
            }
            let datetime2 = SqlDateTime2 {
                days: u32::try_from(days(&p)?).map_err(|_| invalid)?,
                time: SqlTime {
                    time_nanoseconds: reject_fraction_past_scale(ticks(&p)?, app_scale, truncated)?,
                    scale: MAX_DATETIME_SCALE,
                },
            };
            if sql_type == SQL_TYPE_TIMESTAMP {
                return Ok((SqlType::DateTime2(Some(datetime2)), Some(metadata)));
            }
            let offset = p.tz_hour * 60 + p.tz_minute;
            // The struct is local wall clock; the wire carries UTC, so the
            // offset is subtracted here. `extract_datetime_parts` adds it back.
            let utc = i64::from(datetime2.days) * TICKS_PER_DAY
                + i64::try_from(datetime2.time.time_nanoseconds).map_err(|_| invalid)?
                - i64::from(offset) * 600_000_000;
            let days = utc.div_euclid(TICKS_PER_DAY);
            if !(0..=MAX_DAYS_SINCE_0001).contains(&days) {
                return Err(invalid);
            }
            let value = SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: u32::try_from(days).map_err(|_| invalid)?,
                    time: SqlTime {
                        time_nanoseconds: u64::try_from(utc.rem_euclid(TICKS_PER_DAY))
                            .map_err(|_| invalid)?,
                        scale: MAX_DATETIME_SCALE,
                    },
                },
                offset,
            };
            Ok((SqlType::DateTimeOffset(Some(value)), Some(metadata)))
        }
        other => Err(ParamBuildError::UnsupportedSqlType(other)),
    }
}

/// Rejects a fraction the declared scale cannot carry. Nothing is rescaled -
/// the wire scale is always [`MAX_DATETIME_SCALE`], so the ticks either pass
/// through untouched or the value is refused. A dropped zero is silent,
/// matching `if (c != '0')` in `sqlccnvt.cpp:7823`.
fn reject_fraction_past_scale(
    ticks: u64,
    scale: u8,
    on_truncation: ParamBuildError,
) -> Result<u64, ParamBuildError> {
    let divisor = 10u64.pow(u32::from(MAX_DATETIME_SCALE - scale));
    if !ticks.is_multiple_of(divisor) {
        return Err(on_truncation);
    }
    Ok(ticks)
}

/// Typed NULL for a bound parameter.
///
/// The type comes from `sql_type` whether or not the binding was defaulted: the
/// C type only says how the value buffer would have been read, and a NULL has no
/// buffer to read. msodbcsql does the same - `CRPCSQLSender::SendParamList`
/// (`Sql/Ntdbms/sqlncli/odbc/sqlccmd.cpp`) builds the `@Pn <type>` declaration
/// from `lpparam->fSqlType` and never consults the bound C type.
///
/// `column_size` and `decimal_digits` come straight from the application, so
/// every value that participates in the `@P1 <type>` declaration is checked
/// before it is rendered: emitting `decimal(0,0)` or `char(0)` would otherwise
/// fail server-side with an opaque syntax error. The two reach here with
/// different histories, though. `SQLBindParameter` has already screened
/// `column_size` with `parameter_column_size_is_valid`, so that half is a
/// backstop - see [`fixed_length`]. Scale is not screened there, so for
/// `decimal_digits` this is the primary check and its `HY104` really is
/// reported later than msodbcsql's `CheckSqlScale`; the parameter plan records
/// that timing as an accepted divergence.
///
/// The returned [`RpcTypeMetadata`] is the *only* place precision and scale are
/// carried. [`RpcParameter`] uses it to render the declaration and to write the
/// wire `TYPE_INFO`, so the two cannot drift apart.
fn typed_null(
    sql_type: SqlSmallInt,
    column_size: usize,
    decimal_digits: SqlSmallInt,
    udt_names: Option<&UdtNames>,
) -> Result<TypedValue, ParamBuildError> {
    let value = match sql_type {
        SQL_BIT => SqlType::Bit(None),
        SQL_TINYINT => SqlType::TinyInt(None),
        SQL_SMALLINT => SqlType::SmallInt(None),
        SQL_INTEGER => SqlType::Int(None),
        SQL_BIGINT => SqlType::BigInt(None),
        SQL_REAL => SqlType::Real(None),
        SQL_FLOAT | SQL_DOUBLE => SqlType::Float(None),
        SQL_DECIMAL => {
            let metadata = decimal_metadata(column_size, decimal_digits)?;
            return Ok((SqlType::Decimal(None), Some(metadata)));
        }
        SQL_NUMERIC => {
            let metadata = decimal_metadata(column_size, decimal_digits)?;
            return Ok((SqlType::Numeric(None), Some(metadata)));
        }
        SQL_CHAR => SqlType::Char(None, fixed_length(column_size, SQL_PREC_BIGCHARBINARY)?),
        SQL_VARCHAR => match variable_length(column_size, SQL_PREC_BIGCHARBINARY) {
            Some(length) => SqlType::Varchar(None, length),
            None => SqlType::VarcharMax(None),
        },
        SQL_LONGVARCHAR => SqlType::Text(None),
        SQL_WCHAR => SqlType::NChar(None, fixed_length(column_size, SQL_PREC_NCHAR)?),
        SQL_WVARCHAR => match variable_length(column_size, SQL_PREC_NCHAR) {
            Some(length) => SqlType::NVarchar(None, length),
            None => SqlType::NVarcharMax(None),
        },
        SQL_WLONGVARCHAR => SqlType::NText(None),
        SQL_BINARY => SqlType::Binary(None, fixed_length(column_size, SQL_PREC_BIGCHARBINARY)?),
        SQL_VARBINARY => match variable_length(column_size, SQL_PREC_BIGCHARBINARY) {
            Some(length) => SqlType::VarBinary(None, length),
            None => SqlType::VarBinaryMax(None),
        },
        SQL_LONGVARBINARY => SqlType::Image(None),
        SQL_GUID => SqlType::Uuid(None),
        SQL_TYPE_DATE => SqlType::Date(None),
        SQL_TYPE_TIME | SQL_SS_TIME2 => {
            let (metadata, _) = datetime_metadata(decimal_digits)?;
            return Ok((SqlType::Time(None), Some(metadata)));
        }
        SQL_TYPE_TIMESTAMP => {
            let (metadata, _) = datetime_metadata(decimal_digits)?;
            return Ok((SqlType::DateTime2(None), Some(metadata)));
        }
        SQL_SS_TIMESTAMPOFFSET => {
            let (metadata, _) = datetime_metadata(decimal_digits)?;
            return Ok((SqlType::DateTimeOffset(None), Some(metadata)));
        }
        SQL_SS_XML => SqlType::Xml(None),
        SQL_SS_JSON => SqlType::Json(None),
        // A NULL `sql_variant` carries no payload, so the inner type only has to
        // be a legal one - it never reaches the wire.
        SQL_SS_VARIANT => SqlType::Variant(Box::new(SqlType::Varchar(None, 1))),
        SQL_SS_VECTOR => {
            let (dimensions, base_type) = vector_metadata(column_size, decimal_digits)?;
            SqlType::Vector(None, dimensions, base_type)
        }
        // A NULL UDT still names its type: the server resolves the parameter
        // from the header, which carries the name whether or not there is a
        // payload.
        SQL_SS_UDT => SqlType::Udt(udt_type_name(udt_names)?, None),
        // `SQL_SS_TABLE` is a separate feature (AB#48148) and has no binding
        // here, so it is rejected up front.
        other => return Err(ParamBuildError::UnsupportedSqlType(other)),
    };
    Ok((value, None))
}

/// Length of a fixed-width `char`/`nchar`/`binary` declaration. Zero-length and
/// oversized declarations are invalid T-SQL and have no `max` spelling.
///
/// Matches msodbcsql for ODBC 3.x applications: `CheckSqlPrec`
/// (`Sql/Ntdbms/sqlncli/odbc/sqlcdesc.cpp`) rejects a zero `ColumnSize` on these
/// types with `HY104`, and only clamps it to the maximum for a 2.x application
/// (`IS2xAPP`). `SQLBindParameter` reports the same `HY104` in the same phase
/// msodbcsql does, through `parameter_column_size_is_valid`, so this is a
/// backstop rather than the primary check.
/// `varchar`/`nvarchar` differ deliberately -- see [`variable_length`].
fn fixed_length(column_size: usize, max: usize) -> Result<u16, ParamBuildError> {
    u16::try_from(column_size)
        .ok()
        .filter(|_| (1..=max).contains(&column_size))
        .ok_or(ParamBuildError::InvalidParameterSize(column_size))
}

/// Length of a `varchar`/`nvarchar`/`varbinary` declaration, or `None` for the
/// `max` spelling.
///
/// `SQLDescribeParam` reports 0 for `*(max)` parameters, and an application may
/// legitimately pass a `ColumnSize` past the non-`max` limit; both widen to
/// `max` rather than erroring, matching `RpcParameter::get_sql_name`.
///
/// msodbcsql draws the same line at 0: against a Yukon-or-later server
/// `CheckSqlPrecScale` checks only the upper bound for these types
/// (`sqlcdesc.cpp:11722` for `SQL_WVARCHAR`, `:11748` for `SQL_VARCHAR`) and
/// skips the zero check the fixed-length types get, because 0 *is* the `max`
/// spelling. Past the bound it does report `HY104` - so does the bind gate,
/// which makes the widening here unreachable through the API.
fn variable_length(column_size: usize, max: usize) -> Option<u16> {
    if column_size == 0 || column_size > max {
        None
    } else {
        u16::try_from(column_size).ok()
    }
}

fn decimal_metadata(
    column_size: usize,
    decimal_digits: SqlSmallInt,
) -> Result<RpcTypeMetadata, ParamBuildError> {
    let precision = u8::try_from(column_size)
        .ok()
        .filter(|_| (1..=SQL_PREC_NUMERIC).contains(&column_size))
        .ok_or(ParamBuildError::InvalidParameterSize(column_size))?;
    let scale = u8::try_from(decimal_digits)
        .ok()
        .filter(|scale| *scale <= precision)
        .ok_or(ParamBuildError::InvalidDecimalDigits(decimal_digits))?;
    Ok(RpcTypeMetadata {
        precision: Some(precision),
        scale: Some(scale),
    })
}

/// Temporal parameters are always declared at the maximum fractional-seconds
/// scale, whatever the application asked for. Returns that declaration and the
/// validated application scale together, so a caller cannot obtain one without
/// the other having been checked.
///
/// Measured, not derived: retail 18.6.2.1 reports `SQL_DESC_SCALE` 7 for
/// `time`, `datetime2` and `datetimeoffset` parameters under every combination
/// of `ColumnSize` and `DecimalDigits`, including an explicit 0.
/// `TemporalParamsAreDeclaredAtMaximumScale` is the measurement, and
/// `sqlccmd.cpp:2806` says the same in passing - "the time(n) portion is
/// normalized to maximum precision".
///
/// `DecimalDigits` still bounds the *value*: a fraction it cannot carry is
/// `22008` even though the declaration would hold it. msodbcsql draws the same
/// line.
fn datetime_metadata(
    decimal_digits: SqlSmallInt,
) -> Result<(RpcTypeMetadata, u8), ParamBuildError> {
    let app_scale = u8::try_from(decimal_digits)
        .ok()
        .filter(|scale| *scale <= MAX_DATETIME_SCALE)
        .ok_or(ParamBuildError::InvalidDecimalDigits(decimal_digits))?;
    Ok((
        RpcTypeMetadata {
            precision: None,
            scale: Some(MAX_DATETIME_SCALE),
        },
        app_scale,
    ))
}

/// Builds the wire name for a UDT parameter from the IPD's `SQL_CA_SS_UDT_*`
/// fields.
///
/// Those fields have two sources: the application, via `SQLSetDescField`, and
/// the server, via the `suggested_user_type_*` columns that `SQLDescribeParam`
/// copies into the IPD (see `refine_ipd`). An application-supplied identity
/// wins. The type name itself is mandatory - with neither source the server
/// cannot resolve the parameter. msodbcsql refuses the same binding
/// (`sqlccmd.cpp:9977`).
fn udt_type_name(names: Option<&UdtNames>) -> Result<UdtTypeName, ParamBuildError> {
    let names = names.filter(|n| !n.type_name.is_empty());
    let Some(names) = names else {
        return Err(ParamBuildError::MissingUdtTypeName);
    };
    Ok(UdtTypeName::new(
        Some(names.catalog.clone()).filter(|s| !s.is_empty()),
        Some(names.schema.clone()).filter(|s| !s.is_empty()),
        names.type_name.clone(),
    ))
}

/// Builds the RPC parameter for a table-valued parameter.
///
/// The top-level binding supplies the three-part type name (from the IPD's
/// `SQL_CA_SS_*` name fields, threaded here as `udt_names`) and the row count
/// (its octet-length slot: a non-negative count, or `SQL_DEFAULT_PARAM`/absent for an
/// empty table). Each constituent column — captured while the TVP was the
/// parameter focus — supplies one `SqlType` per row through the same scalar
/// conversion a top-level parameter uses. JSON is the exception: its descriptor
/// remains native JSON while its TVP metadata and cells use `nvarchar(max)`.
///
/// # Safety
/// `tvp` and every column in `columns` must satisfy the `SQLBindParameter`
/// contract for the duration of this call; their value and indicator buffers
/// are read here. `bind_offset` positions the top-level table binding;
/// `column_bind_offset` and `column_bind_type` describe its independent child layout.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn build_tvp_param(
    name: Option<ParameterName>,
    tvp: &BoundParam,
    udt_names: Option<&UdtNames>,
    columns: &[Option<BoundParam>],
    bind_offset: isize,
    column_bind_offset: isize,
    column_bind_type: SqlULen,
    client_encoding: ClientEncoding,
) -> Result<RpcParameter, ParamBuildError> {
    let type_name = tvp_type_name(udt_names)?;

    // A null length pointer or SQL_DEFAULT_PARAM means an empty table. Other
    // negative indicators are not row counts and must not silently become an
    // empty/default TVP.
    let row_count = unsafe { tvp_row_count(tvp, bind_offset) }?;
    let Some(row_count) = row_count.filter(|&n| n > 0) else {
        return Ok(RpcParameter::new(
            name,
            StatusFlags::DEFAULT_VALUE,
            SqlType::Table(type_name, None),
        ));
    };

    if row_count > tvp.column_size {
        return Err(ParamBuildError::InvalidTvpRowCount);
    }

    // Column templates (type only), with precision/scale for the types whose
    // metadata lives inside the value.
    let mut column_defs = Vec::new();
    column_defs
        .try_reserve(columns.len())
        .map_err(|_| ParamBuildError::MemoryAllocation)?;
    for (index, column) in columns.iter().enumerate() {
        let column = column
            .as_ref()
            .ok_or(ParamBuildError::TvpColumnUnbound(index))?;
        column_defs.push(tvp_column_def(column)?);
    }

    // Rows, built column-major from the captured column arrays and transposed.
    let mut rows = Vec::new();
    rows.try_reserve(row_count)
        .map_err(|_| ParamBuildError::MemoryAllocation)?;
    for row in 0..row_count {
        let mut cells = Vec::new();
        cells
            .try_reserve(columns.len())
            .map_err(|_| ParamBuildError::MemoryAllocation)?;
        for (index, column) in columns.iter().enumerate() {
            let column = column
                .as_ref()
                .ok_or(ParamBuildError::TvpColumnUnbound(index))?;
            let positioned = column
                .for_row(row, column_bind_offset, column_bind_type)
                .map_err(|ParamArrayLayoutError::InvalidValueStride { .. }| {
                    ParamBuildError::InvalidBufferLength
                })?;
            if unsafe { tvp_cell_data_at_exec_indicator(&positioned) }.is_some() {
                return Err(ParamBuildError::TvpColumnDataAtExec(index));
            }
            let value = unsafe { bound_tvp_cell_to_value(&positioned, client_encoding) }.map_err(
                |error| ParamBuildError::TvpCellConversion {
                    row,
                    column: index,
                    diagnostic: error.diag(),
                },
            )?;
            cells.push(value);
        }
        rows.push(cells);
    }

    Ok(RpcParameter::new(
        name,
        StatusFlags::NONE,
        SqlType::Table(type_name, Some(TvpTableData::new(column_defs, rows))),
    ))
}

pub(crate) fn build_tvp_param_from_dae(
    name: Option<ParameterName>,
    udt_names: Option<&UdtNames>,
    columns: &[Option<BoundParam>],
    tvp_index: usize,
    row_count: usize,
    buffered_cells: &mut [crate::handles::stmt::BufferedTvpCell],
    client_encoding: ClientEncoding,
) -> Result<RpcParameter, ParamBuildError> {
    let type_name = tvp_type_name(udt_names)?;
    if row_count == 0 {
        return Ok(RpcParameter::new(
            name,
            StatusFlags::DEFAULT_VALUE,
            SqlType::Table(type_name, None),
        ));
    }

    let mut column_defs = Vec::new();
    column_defs
        .try_reserve(columns.len())
        .map_err(|_| ParamBuildError::MemoryAllocation)?;
    for (index, column) in columns.iter().enumerate() {
        let column = column
            .as_ref()
            .ok_or(ParamBuildError::TvpColumnUnbound(index))?;
        column_defs.push(tvp_column_def(column)?);
    }

    let expected_cells = row_count
        .checked_mul(columns.len())
        .ok_or(ParamBuildError::MemoryAllocation)?;
    let mut cells = Vec::new();
    cells
        .try_reserve_exact(expected_cells)
        .map_err(|_| ParamBuildError::MemoryAllocation)?;
    for cell in buffered_cells
        .iter_mut()
        .filter(|cell| cell.tvp_index == tvp_index)
    {
        cells.push(cell);
    }
    if cells.len() != expected_cells {
        return Err(ParamBuildError::InvalidBufferLength);
    }

    let mut rows = Vec::new();
    rows.try_reserve(row_count)
        .map_err(|_| ParamBuildError::MemoryAllocation)?;
    let mut cells = cells.into_iter();
    for row_index in 0..row_count {
        let mut row = Vec::new();
        row.try_reserve(columns.len())
            .map_err(|_| ParamBuildError::MemoryAllocation)?;
        for (column_index, column) in columns.iter().enumerate() {
            let cell = cells.next().ok_or(ParamBuildError::InvalidBufferLength)?;
            if cell.row_index != row_index || cell.column_index != column_index {
                return Err(ParamBuildError::InvalidBufferLength);
            }
            let column = column
                .as_ref()
                .ok_or(ParamBuildError::TvpColumnUnbound(column_index))?;
            let value = match cell.value.take() {
                Some(value) => normalize_tvp_cell(column, value),
                None => buffered_tvp_cell_to_value(
                    column,
                    &mut cell.bytes,
                    cell.is_null,
                    client_encoding,
                ),
            }
            .map_err(
                |error: ParamBuildError| ParamBuildError::TvpCellConversion {
                    row: row_index,
                    column: column_index,
                    diagnostic: error.diag(),
                },
            )?;
            row.push(value);
        }
        rows.push(row);
    }

    Ok(RpcParameter::new(
        name,
        StatusFlags::NONE,
        SqlType::Table(type_name, Some(TvpTableData::new(column_defs, rows))),
    ))
}

/// Converts a TVP cell `SQLPutData` collected, exactly as the materialized
/// table converts it.
pub(crate) fn buffered_tvp_cell_to_value(
    column: &BoundParam,
    bytes: &mut Vec<u8>,
    is_null: bool,
    client_encoding: ClientEncoding,
) -> Result<SqlType, ParamBuildError> {
    normalize_tvp_cell(
        column,
        buffered_dae_to_value(column, bytes, is_null, client_encoding)?.0,
    )
}

/// The type name and column definitions a data-at-execution TVP streams with:
/// its header goes out when the RPC opens and its rows follow as the
/// application supplies them.
///
/// `None` when the type name or a column's metadata cannot be resolved up
/// front. Such a table is collected instead, and the problem is reported when
/// it is materialized.
pub(crate) fn streamed_tvp_definition(
    udt_names: Option<&UdtNames>,
    columns: &[Option<BoundParam>],
) -> Option<(TvpTypeName, Vec<TvpColumnDef>)> {
    let type_name = tvp_type_name(udt_names).ok()?;
    if columns.is_empty() {
        return None;
    }
    let mut definitions = Vec::new();
    definitions.try_reserve_exact(columns.len()).ok()?;
    for column in columns {
        definitions.push(tvp_column_def(column.as_ref()?).ok()?);
    }
    Some((type_name, definitions))
}

/// Whether a TVP cell supplied at execution can go to the wire chunk by chunk.
///
/// Only an unbounded MAX column with a C type of the same family qualifies:
/// there the materialized conversion applies no length bound and the
/// per-chunk [`DaeTranscode`] produces the bytes it would. Every other cell is
/// collected and converted whole, so its truncation and conversion rules are
/// unchanged; it is bounded by one cell, not the table.
pub(crate) fn tvp_cell_streams(column: &BoundParam) -> bool {
    let same_family = match column.sql_type {
        SQL_VARCHAR | SQL_WVARCHAR => matches!(column.c_type, SQL_C_CHAR | SQL_C_WCHAR),
        SQL_VARBINARY => column.c_type == SQL_C_BINARY,
        _ => false,
    };
    same_family
        && tvp_column_def(column).is_ok_and(|definition| {
            matches!(
                definition.column_type,
                SqlType::VarcharMax(_) | SqlType::NVarcharMax(_) | SqlType::VarBinaryMax(_)
            )
        })
}

/// # Safety
/// The binding's buffers must remain valid through this row's collection.
pub(crate) unsafe fn bound_tvp_cell_to_value(
    column: &BoundParam,
    client_encoding: ClientEncoding,
) -> Result<SqlType, ParamBuildError> {
    if column.sql_type == SQL_SS_JSON {
        let length = match unsafe { read_indicator(column) }? {
            Indicator::Null => return Ok(SqlType::NVarcharMax(None)),
            Indicator::Length(length) => length,
        };
        let value = unsafe { read_param_value(column, length) }?;
        return json_tvp_input_text(value, client_encoding)
            .map(|text| SqlType::NVarcharMax(Some(text)));
    }
    unsafe { stamp_numeric_apd(column) };
    if column.c_type == SQL_C_NUMERIC
        && matches!(sql_family(column.sql_type), Some(SqlFamily::Decimal))
    {
        return unsafe { numeric_tvp_cell_value(column) };
    }
    let ((value, _), _) = unsafe { bound_param_to_value_with_outcome(column, None) }?;
    normalize_tvp_cell(column, value)
}

/// # Safety
/// The binding's buffers must remain valid through this conversion.
unsafe fn numeric_tvp_cell_value(column: &BoundParam) -> Result<SqlType, ParamBuildError> {
    if is_output_only(column.input_output_type) {
        return typed_null(
            column.sql_type,
            column.column_size,
            column.decimal_digits,
            None,
        )
        .map(|value| value.0);
    }
    let len_spec = match unsafe { read_indicator(column) }? {
        Indicator::Null => {
            return typed_null(
                column.sql_type,
                column.column_size,
                column.decimal_digits,
                None,
            )
            .map(|value| value.0);
        }
        Indicator::Length(len) => len,
    };
    let AppValue::Numeric(source) = unsafe { read_param_value(column, len_spec) }? else {
        return Err(ParamBuildError::ConversionNotImplemented);
    };
    let source_scale = if numeric_apd_matches_ipd(column) {
        i64::from(source.scale)
    } else {
        i64::from(column.app_scale)
    };
    let magnitude = i128::try_from(u128::from_le_bytes(source.val))
        .map_err(|_| ParamBuildError::Value(ConvError::OutOfRange))?;
    let mantissa = if source.sign == 0 {
        -magnitude
    } else {
        magnitude
    };
    normalize_tvp_decimal(column, mantissa, source_scale)
}

fn legacy_lob_to_max(value: SqlType) -> SqlType {
    match value {
        SqlType::Text(value) => SqlType::VarcharMax(value),
        SqlType::NText(value) => SqlType::NVarcharMax(value),
        SqlType::Image(value) => SqlType::VarBinaryMax(value),
        other => other,
    }
}

fn normalize_tvp_cell(column: &BoundParam, value: SqlType) -> Result<SqlType, ParamBuildError> {
    let mut value = legacy_lob_to_max(value);
    if column.sql_type == SQL_LONGVARCHAR
        && let SqlType::VarcharMax(Some(string)) = &mut value
    {
        let maximum = column.column_size.min(SQL_PREC_TEXTIMAGE);
        string.set_narrow_string_byte_limit(maximum);
    }

    let parts = match &value {
        SqlType::Decimal(Some(parts)) | SqlType::Numeric(Some(parts)) => parts,
        _ => return Ok(value),
    };
    let magnitude = i128::try_from(parts.magnitude())
        .map_err(|_| ParamBuildError::Value(ConvError::OutOfRange))?;
    let mantissa = if parts.is_positive {
        magnitude
    } else {
        -magnitude
    };
    normalize_tvp_decimal(column, mantissa, i64::from(parts.scale))
}

fn normalize_tvp_decimal(
    column: &BoundParam,
    mantissa: i128,
    source_scale: i64,
) -> Result<SqlType, ParamBuildError> {
    let metadata = decimal_metadata(column.column_size, column.decimal_digits)?;
    let precision = metadata.precision.unwrap_or(0);
    let scale = metadata.scale.unwrap_or(0);
    let (scaled, _) = rescale_mantissa(mantissa, source_scale, scale)?;
    Ok(decimal_of(
        column.sql_type,
        decimal_from_magnitude(scaled, precision, scale)?,
    ))
}

/// The three-part table type name for a TVP, from its IPD name fields. The
/// type name is required; the schema is optional (the server resolves an
/// unqualified name against the default schema), and the catalog is omitted —
/// SQL Server forbids a cross-database TVP type.
fn tvp_type_name(names: Option<&UdtNames>) -> Result<TvpTypeName, ParamBuildError> {
    let names = names.filter(|n| !n.tvp_type_name.is_empty());
    let Some(names) = names else {
        return Err(ParamBuildError::MissingTableTypeName);
    };
    Ok(TvpTypeName::new(
        Some(names.schema.clone()).filter(|s| !s.is_empty()),
        names.tvp_type_name.clone(),
    ))
}

/// A column definition from a captured column binding: its type template plus
/// precision/scale for the types whose wire metadata is not carried by a
/// `None`-valued template (`Decimal`/`Numeric`/`Time`/`DateTime2`/
/// `DateTimeOffset`).
fn tvp_column_def(column: &BoundParam) -> Result<TvpColumnDef, ParamBuildError> {
    // JSON TVP columns always use text transport, even after JSON negotiation.
    if column.sql_type == SQL_SS_JSON {
        return Ok(TvpColumnDef::new(SqlType::NVarcharMax(None)));
    }
    let (template, metadata) = typed_null(
        column.sql_type,
        column.column_size,
        column.decimal_digits,
        None,
    )?;
    let mut def = TvpColumnDef::new(legacy_lob_to_max(template));
    if let Some(metadata) = metadata {
        def.precision = metadata.precision;
        def.scale = metadata.scale;
    }
    Ok(def)
}

/// The row count from the TVP's octet-length slot, or `None` for an empty table.
///
/// # Safety
/// Both indicator pointers, after `bind_offset`, must be null or address a readable `SqlLen`.
pub(crate) unsafe fn tvp_row_count(
    tvp: &BoundParam,
    bind_offset: isize,
) -> Result<Option<usize>, ParamBuildError> {
    let positioned = tvp.with_bind_offset(bind_offset);
    if !positioned.strlen_or_ind_ptr.is_null()
        && unsafe { positioned.strlen_or_ind_ptr.read_unaligned() } == SQL_NULL_DATA
    {
        return Err(ParamBuildError::InvalidTvpRowCount);
    }
    if positioned.octet_length_ptr.is_null() {
        return Ok(None);
    }
    let indicator = unsafe { positioned.octet_length_ptr.read_unaligned() };
    if indicator == SQL_DEFAULT_PARAM {
        return Ok(None);
    }
    usize::try_from(indicator)
        .map(Some)
        .map_err(|_| ParamBuildError::InvalidTvpRowCount)
}

/// Recovers a vector's dimension count and base type from the `ColumnSize` and
/// `DecimalDigits` that `SQLDescribeParam` reported.
///
/// `ColumnSize` is the size of the whole client buffer - a
/// [`SqlSsVectorLayout`] header followed by `dimensions` elements. msodbcsql
/// always exchanges those elements as 4-byte floats regardless of the
/// server-side base type, so the element width is
/// [`SQL_SS_VECTOR_ELEMENT_SIZE`] and not the base type's own width.
/// `DecimalDigits` carries the base type (`0` = float32, `1` = float16),
/// mirroring `SQL_SS_VECTOR`'s scale descriptor field. A partial element
/// rounds down, as msodbcsql's integer division does for output and
/// data-at-execution parameters (`sqlccmd.cpp:7685`, `:7707-7708`).
fn vector_metadata(
    column_size: usize,
    base_type: SqlSmallInt,
) -> Result<(u16, VectorBaseType), ParamBuildError> {
    let payload_size = column_size
        .checked_sub(std::mem::size_of::<SqlSsVectorLayout>())
        .ok_or(ParamBuildError::Vector(
            crate::conversion::vector::VectorError::BufferSize,
        ))?;
    let dimensions = u16::try_from(payload_size / SQL_SS_VECTOR_ELEMENT_SIZE)
        .map_err(|_| ParamBuildError::Vector(crate::conversion::vector::VectorError::Dimension))?;
    let base_type = crate::conversion::vector::base_type(i32::from(base_type))
        .map_err(ParamBuildError::Vector)?;
    if dimensions == 0 || dimensions > base_type.max_dimensions() {
        return Err(ParamBuildError::Vector(
            crate::conversion::vector::VectorError::Dimension,
        ));
    }
    Ok((dimensions, base_type))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::SQL_BIND_BY_COLUMN;
    use crate::api::odbc_types::{
        SQL_C_BIT, SQL_C_CHAR, SQL_C_DEFAULT, SQL_C_DOUBLE, SQL_C_FLOAT, SQL_C_GUID, SQL_C_LONG,
        SQL_C_NUMERIC, SQL_C_SBIGINT, SQL_C_SLONG, SQL_C_SS_TIME2, SQL_C_SS_TIMESTAMPOFFSET,
        SQL_C_STINYINT, SQL_C_TINYINT, SQL_C_TYPE_DATE, SQL_C_TYPE_TIME, SQL_C_TYPE_TIMESTAMP,
        SQL_C_UBIGINT, SQL_C_WCHAR, SQL_DATA_AT_EXEC, SQL_DEFAULT_PARAM, SQL_NO_TOTAL, SQL_NTS,
        SQL_NULL_DATA, SQL_PARAM_INPUT, SQL_SS_UDT, SqlULen,
    };
    use crate::api::sqlstate::SQLSTATE_22018;
    use std::ffi::c_void;

    /// A `ColumnSize` past every non-`max` limit, as an application binding an
    /// unbounded value may plausibly pass. Not an ODBC constant: msodbcsql's
    /// unbounded sentinel is `0`, so there is no header name for this value.
    const OVERSIZED_COLUMN_SIZE: SqlULen = 2_147_483_647;

    fn param(c_type: SqlSmallInt, ptr: *mut c_void, ind: *mut SqlLen) -> BoundParam {
        BoundParam {
            input_output_type: SQL_PARAM_INPUT,
            c_type,
            sql_type: 0,
            column_size: 0,
            decimal_digits: 0,
            app_datetime_interval_code: None,
            sql_datetime_interval_code: None,
            app_precision: 0,
            app_scale: 0,
            parameter_value_ptr: ptr,
            buffer_length: 0,
            strlen_or_ind_ptr: ind,
            octet_length_ptr: ind,
        }
    }

    /// A parameter bound with `SQL_C_DEFAULT`, whose `c_type` `SQLBindParameter`
    /// has already resolved - nothing then distinguishes it from an explicit
    /// bind of that same C type.
    fn default_param(sql_type: SqlSmallInt, ind: *mut SqlLen) -> BoundParam {
        let mut p = param(SQL_C_CHAR, std::ptr::null_mut(), ind);
        p.sql_type = sql_type;
        p
    }

    /// A `SQL_C_BINARY` binding. `ParameterType` is carried because a NULL is
    /// typed from it alone - the C type says only how a value buffer would have
    /// been read, and a NULL has no buffer.
    fn binary_param(ptr: *mut c_void, ind: *mut SqlLen) -> BoundParam {
        let mut p = param(SQL_C_BINARY, ptr, ind);
        p.sql_type = SQL_VARBINARY;
        p
    }

    fn int_param(
        c_type: SqlSmallInt,
        sql_type: SqlSmallInt,
        ptr: *mut c_void,
        ind: *mut SqlLen,
    ) -> BoundParam {
        let mut p = param(c_type, ptr, ind);
        p.sql_type = sql_type;
        p
    }

    #[test]
    fn matching_integer_bindings_read_unaligned_and_honor_indicators() {
        #[repr(align(8))]
        struct Buffer([u8; 9]);

        let cases = &[
            (
                SQL_C_TINYINT,
                SQL_TINYINT,
                &[255][..],
                SqlType::TinyInt(Some(255)),
                SqlType::TinyInt(None),
            ),
            (
                SQL_C_SHORT,
                SQL_SMALLINT,
                &i16::MIN.to_ne_bytes(),
                SqlType::SmallInt(Some(i16::MIN)),
                SqlType::SmallInt(None),
            ),
            (
                SQL_C_LONG,
                SQL_INTEGER,
                &i32::MIN.to_ne_bytes(),
                SqlType::Int(Some(i32::MIN)),
                SqlType::Int(None),
            ),
            (
                SQL_C_SBIGINT,
                SQL_BIGINT,
                &i64::MAX.to_ne_bytes(),
                SqlType::BigInt(Some(i64::MAX)),
                SqlType::BigInt(None),
            ),
        ];
        for (c_type, sql_type, bytes, expected, null) in cases {
            let mut storage = Buffer([0; 9]);
            let value = &mut storage.0[1..=bytes.len()];
            value.copy_from_slice(bytes);
            let mut convert = |mut indicator| {
                let binding = int_param(
                    *c_type,
                    *sql_type,
                    value.as_mut_ptr().cast(),
                    &mut indicator,
                );
                unsafe { bound_param_to_value(&binding) }
            };
            assert_eq!(convert(0).unwrap(), (expected.clone(), None));
            assert_eq!(convert(SQL_NULL_DATA).unwrap(), (null.clone(), None));
            assert!(matches!(
                convert(SQL_DEFAULT_PARAM),
                Err(ParamBuildError::InvalidUseOfDefaultParam)
            ));
        }
    }

    // ---- Scalar conversions ---------------------------------------------
    //
    // Each helper binds one fixed-width C buffer and returns the built value, so
    // a case reads as "this struct, that declaration".

    /// Binds `value` as `c_type` against `sql_type` and converts it.
    fn convert_fixed<T>(
        c_type: SqlSmallInt,
        sql_type: SqlSmallInt,
        column_size: SqlULen,
        decimal_digits: SqlSmallInt,
        mut value: T,
    ) -> Result<TypedValue, ParamBuildError> {
        let mut ind: SqlLen = std::mem::size_of::<T>() as SqlLen;
        let mut p = param(c_type, &mut value as *mut T as *mut c_void, &mut ind);
        p.sql_type = sql_type;
        p.column_size = column_size;
        p.decimal_digits = decimal_digits;
        unsafe { bound_param_to_value(&p) }
    }

    /// Binds narrow text against a `decimal`/`numeric` declaration.
    fn convert_decimal(
        sql_type: SqlSmallInt,
        precision: SqlULen,
        scale: SqlSmallInt,
        text: &str,
    ) -> Result<TypedValue, ParamBuildError> {
        let mut bytes = text.as_bytes().to_vec();
        let mut ind: SqlLen = bytes.len() as SqlLen;
        let mut p = param(SQL_C_CHAR, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = sql_type;
        p.column_size = precision;
        p.decimal_digits = scale;
        unsafe { bound_param_to_value(&p) }
    }

    fn numeric_struct(magnitude: u128, sign: u8, scale: i8) -> SqlNumericStruct {
        SqlNumericStruct {
            precision: 38,
            scale,
            sign,
            val: magnitude.to_le_bytes(),
        }
    }

    #[test]
    fn numeric_rpc_declaration_uses_ipd_independently_of_apd_and_value_header() {
        use mssql_tds::test_client_support::rpc_parameter_declaration;

        for sql_type in [SQL_NUMERIC, SQL_DECIMAL] {
            let type_name = if sql_type == SQL_NUMERIC {
                "numeric"
            } else {
                "decimal"
            };
            let mut source = numeric_struct(12345, 1, 2);
            source.precision = 8;
            let mut indicator = 0;
            let mut binding = param(SQL_C_NUMERIC, (&raw mut source).cast(), &mut indicator);
            binding.sql_type = sql_type;
            binding.column_size = 12;
            binding.decimal_digits = 2;
            binding.app_scale = 2;

            for (app_precision, source_precision) in [(8, 8), (12, 8), (12, 10)] {
                binding.app_precision = app_precision;
                source.precision = source_precision;
                let ((_, wire_metadata), _) =
                    unsafe { bound_param_to_value_with_outcome(&binding, None) }.unwrap();
                assert_eq!(
                    wire_metadata.unwrap().precision,
                    Some(if app_precision == 12 {
                        source_precision
                    } else {
                        12
                    })
                );
                let (parameter, outcome) =
                    unsafe { bound_param_to_rpc(Some("@P1".into()), &binding, None, false) }
                        .unwrap();
                assert_eq!(outcome, ConvOk::Exact);
                assert_eq!(
                    rpc_parameter_declaration(&parameter).unwrap(),
                    format!("{type_name}(12,2)")
                );
            }
        }
    }

    /// `app_precision` stays 0, so these never match the IPD and always read
    /// `val[]` at `app_scale`.
    fn convert_numeric(
        source: SqlNumericStruct,
        app_scale: SqlSmallInt,
        sql_type: SqlSmallInt,
        precision: SqlULen,
        scale: SqlSmallInt,
    ) -> Result<(TypedValue, ConvOk), ParamBuildError> {
        let mut ind = std::mem::size_of::<SqlNumericStruct>() as SqlLen;
        let mut p = param(SQL_C_NUMERIC, std::ptr::null_mut(), &mut ind);
        p.sql_type = sql_type;
        p.column_size = precision;
        p.decimal_digits = scale;
        p.app_scale = app_scale;
        decimal_from_numeric(&p, source)
    }

    #[test]
    fn a_numeric_uses_apd_scale_and_rescales_exactly() {
        let source = numeric_struct(15, 1, 9);
        let ((value, _), outcome) = convert_numeric(source, 1, SQL_DECIMAL, 10, 3).unwrap();
        assert_eq!(outcome, ConvOk::Exact);
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 10, 3, 1500)))
        );

        let source = numeric_struct(1500, 1, -7);
        let ((value, _), outcome) = convert_numeric(source, 3, SQL_NUMERIC, 10, 1).unwrap();
        assert_eq!(outcome, ConvOk::Exact);
        assert_eq!(
            value,
            SqlType::Numeric(Some(DecimalParts::new(true, 10, 1, 15)))
        );

        let source = numeric_struct(123, 1, 0);
        let ((value, _), outcome) = convert_numeric(source, -1, SQL_DECIMAL, 6, 0).unwrap();
        assert_eq!(outcome, ConvOk::Exact);
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 6, 0, 1230)))
        );
    }

    #[test]
    fn a_numeric_nonzero_fraction_returns_truncated() {
        let source = numeric_struct(1551, 1, 0);
        let ((value, _), outcome) = convert_numeric(source, 3, SQL_DECIMAL, 10, 1).unwrap();
        assert_eq!(outcome, ConvOk::Truncated);
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 10, 1, 15)))
        );
    }

    #[test]
    fn a_negative_numeric_zero_is_normalized_positive() {
        let source = numeric_struct(0, 0, 0);
        let ((value, _), outcome) = convert_numeric(source, 4, SQL_DECIMAL, 8, 2).unwrap();
        assert_eq!(outcome, ConvOk::Exact);
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 8, 2, 0)))
        );
    }

    #[test]
    fn a_numeric_enforces_precision_and_full_width_bounds() {
        let overflow = numeric_struct(1000, 1, 0);
        assert_eq!(
            convert_numeric(overflow, 0, SQL_DECIMAL, 3, 0).unwrap_err(),
            ParamBuildError::Value(ConvError::OutOfRange)
        );

        let maximum = numeric_struct(10u128.pow(38) - 1, 1, 0);
        let ((value, _), outcome) = convert_numeric(maximum, 0, SQL_DECIMAL, 38, 0).unwrap();
        assert_eq!(outcome, ConvOk::Exact);
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 38, 0, 10u128.pow(38) - 1)))
        );

        let high_bit = numeric_struct(1u128 << 127, 1, 0);
        assert_eq!(
            convert_numeric(high_bit, 0, SQL_DECIMAL, 38, 0).unwrap_err(),
            ParamBuildError::Value(ConvError::OutOfRange)
        );
    }

    #[test]
    fn a_numeric_with_matching_descriptors_keeps_the_struct_bytes() {
        let source = numeric_struct(1u128 << 127, 2, -1);
        let mut ind = std::mem::size_of::<SqlNumericStruct>() as SqlLen;
        let mut p = param(SQL_C_NUMERIC, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_DECIMAL;
        p.column_size = 38;
        p.decimal_digits = 0;
        p.app_precision = 38;
        p.app_scale = 0;

        let ((value, metadata), outcome) = decimal_from_numeric(&p, source).unwrap();
        assert_eq!(outcome, ConvOk::Exact);
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 38, u8::MAX, 1u128 << 127)))
        );
        assert_eq!(
            metadata,
            Some(RpcTypeMetadata {
                precision: Some(38),
                scale: Some(u8::MAX),
            })
        );
    }

    /// The fast path is keyed on values alone, so a bare `(38, 0)` bind into
    /// `decimal(38,0)` forwards the struct's own scale for SQL Server to
    /// convert, and a mismatched bind reads `val[]` at the APD scale rather
    /// than the struct's. Measured on Driver 18.6.2.1: embedded `12.345`
    /// returns `12` and `12345.00` respectively.
    #[test]
    fn a_numeric_fast_path_depends_only_on_apd_and_ipd_values() {
        let source = numeric_struct(12345, 1, 3);
        let mut ind = std::mem::size_of::<SqlNumericStruct>() as SqlLen;
        let mut p = param(SQL_C_NUMERIC, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_DECIMAL;
        p.column_size = 38;
        p.decimal_digits = 0;
        p.app_precision = 38;
        p.app_scale = 0;

        let ((value, metadata), outcome) = decimal_from_numeric(&p, source).unwrap();
        assert_eq!(outcome, ConvOk::Exact);
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 38, 3, 12345)))
        );
        assert_eq!(metadata.unwrap().scale, Some(3));

        p.column_size = 10;
        p.decimal_digits = 2;
        let ((value, _), outcome) = decimal_from_numeric(&p, source).unwrap();
        assert_eq!(outcome, ConvOk::Exact);
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 10, 2, 1_234_500)))
        );
    }

    /// Off the fast path the APD metadata lands in the application's struct, so
    /// re-executing after aligning the APD with the IPD forwards `(38, 0)` and
    /// sends `12345`, as msodbcsql does, rather than the original `12.345`.
    #[test]
    fn a_numeric_off_the_fast_path_writes_apd_metadata_into_the_struct() {
        use crate::api::odbc_types::SQL_PARAM_OUTPUT;

        fn mismatched(source: &mut SqlNumericStruct, ind: &mut SqlLen) -> BoundParam {
            *source = SqlNumericStruct {
                precision: 5,
                ..numeric_struct(12345, 1, 3)
            };
            let mut p = param(SQL_C_NUMERIC, (source as *mut SqlNumericStruct).cast(), ind);
            p.sql_type = SQL_DECIMAL;
            p.column_size = 10;
            p.decimal_digits = 2;
            p.app_precision = 38;
            p.app_scale = 0;
            p
        }
        fn align(p: &mut BoundParam) {
            p.app_precision = 10;
            p.app_scale = 2;
        }
        let size = std::mem::size_of::<SqlNumericStruct>() as SqlLen;
        let mut source = numeric_struct(0, 1, 0);

        for (ind, configure, expected) in [
            (size, (|_| {}) as fn(&mut BoundParam), (38, 0)),
            (SQL_NTS as SqlLen, |_| {}, (38, 0)),
            (size, align, (5, 3)),
            (SQL_NULL_DATA, |_| {}, (5, 3)),
            (size, |p| p.input_output_type = SQL_PARAM_OUTPUT, (5, 3)),
            (size, |p| p.c_type = SQL_C_BINARY, (5, 3)),
        ] {
            let mut ind = ind;
            let mut p = mismatched(&mut source, &mut ind);
            configure(&mut p);
            unsafe { stamp_numeric_apd(&p) };
            assert_eq!((source.precision, source.scale), expected);
        }

        let mut ind = size;
        let mut p = mismatched(&mut source, &mut ind);
        unsafe { stamp_numeric_apd(&p) };
        align(&mut p);
        let ((value, _), _) = decimal_from_numeric(&p, source).unwrap();
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 38, 0, 12345)))
        );
    }

    fn date_struct(year: i16, month: u16, day: u16) -> crate::api::odbc_types::SqlDateStruct {
        crate::api::odbc_types::SqlDateStruct { year, month, day }
    }

    fn timestamp_struct(
        year: i16,
        month: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        fraction: u32,
    ) -> crate::api::odbc_types::SqlTimestampStruct {
        crate::api::odbc_types::SqlTimestampStruct {
            year,
            month,
            day,
            hour,
            minute,
            second,
            fraction,
        }
    }

    /// `bit` takes the byte as a truth value, not as a 0/1-only enum: msodbcsql
    /// reads the buffer as one `SCHAR` and widens it like a tinyint
    /// (`sqlccnvt.cpp:5057`), so it never rejects another value. Parity, not a
    /// relaxation.
    #[test]
    fn any_non_zero_bit_byte_is_true() {
        for (byte, expected) in [(0u8, false), (1, true), (2, true), (0xFF, true)] {
            let (value, meta) = convert_fixed(SQL_C_BIT, SQL_BIT, 0, 0, byte).unwrap();
            assert_eq!(value, SqlType::Bit(Some(expected)), "byte {byte}");
            assert!(meta.is_none());
        }
    }

    /// A `SQL_C_FLOAT` source is already `real`, so it is carried across at its
    /// own width rather than staged as an `f64` and narrowed back.
    #[test]
    fn a_float_buffer_keeps_its_width() {
        let (value, _) = convert_fixed(SQL_C_FLOAT, SQL_REAL, 0, 0, 1.5f32).unwrap();
        assert_eq!(value, SqlType::Real(Some(1.5)));

        // Widening the other way is lossless and unchecked.
        let (value, _) = convert_fixed(SQL_C_FLOAT, SQL_DOUBLE, 0, 0, 1.5f32).unwrap();
        assert_eq!(value, SqlType::Float(Some(1.5)));

        let (value, _) = convert_fixed(SQL_C_DOUBLE, SQL_DOUBLE, 0, 0, 1.5f64).unwrap();
        assert_eq!(value, SqlType::Float(Some(1.5)));

        // SQL_FLOAT and SQL_DOUBLE are one wire type.
        let (value, _) = convert_fixed(SQL_C_DOUBLE, SQL_FLOAT, 0, 0, -2.25f64).unwrap();
        assert_eq!(value, SqlType::Float(Some(-2.25)));
    }

    /// The `real` underflow rule keys off the source width, not the value: the
    /// same magnitude that is `22003` from `SQL_C_DOUBLE`
    /// (`a_double_outside_the_real_range_is_22003`) is sent unchanged from
    /// `SQL_C_FLOAT`, where nothing narrows.
    ///
    /// Measured on retail 18.6.2.1: `SQL_C_FLOAT` -> `SQL_REAL` at `1e-40`
    /// binds, executes, and the server reports `9.99995e-041`.
    #[test]
    fn a_float_sourced_subnormal_is_not_out_of_range() {
        for v in [1e-40f32, -1e-40f32, f32::MIN_POSITIVE / 2.0] {
            let (value, _) = convert_fixed(SQL_C_FLOAT, SQL_REAL, 0, 0, v).unwrap();
            assert_eq!(value, SqlType::Real(Some(v)), "value {v:e}");
        }
    }

    /// msodbcsql's `real` range check is symmetric - `sqlccnvt.cpp:5519` rejects
    /// a non-zero magnitude below `FLT_MIN` as well as one above `FLT_MAX`, both
    /// as `CVT_PREC` (`IDS_22_003`). Underflow is the half that is easy to miss.
    #[test]
    fn a_double_outside_the_real_range_is_22003() {
        for v in [1e39f64, -1e39, 1e-40, -1e-40] {
            assert_eq!(
                convert_fixed(SQL_C_DOUBLE, SQL_REAL, 0, 0, v).unwrap_err(),
                ParamBuildError::Value(ConvError::OutOfRange),
                "value {v}"
            );
        }
        // The boundaries themselves are representable, and zero is not underflow.
        for v in [0.0f64, f64::from(f32::MAX), f64::from(f32::MIN_POSITIVE)] {
            assert!(
                convert_fixed(SQL_C_DOUBLE, SQL_REAL, 0, 0, v).is_ok(),
                "{v}"
            );
        }
        // `float` is 8 bytes, so nothing narrows and nothing is rejected.
        assert!(convert_fixed(SQL_C_DOUBLE, SQL_DOUBLE, 0, 0, 1e-40f64).is_ok());
    }

    /// An infinity bound to `real` exceeds `FLT_MAX` and is `22003`; a NaN
    /// compares false against every bound and reaches the wire. Both fall out
    /// of the same four comparisons msodbcsql uses.
    #[test]
    fn an_infinite_double_is_out_of_range_but_a_nan_is_not() {
        for v in [f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                convert_fixed(SQL_C_DOUBLE, SQL_REAL, 0, 0, v).unwrap_err(),
                ParamBuildError::Value(ConvError::OutOfRange),
                "value {v}"
            );
        }

        let (value, _) = convert_fixed(SQL_C_DOUBLE, SQL_REAL, 0, 0, f64::NAN).unwrap();
        match value {
            SqlType::Real(Some(f)) => assert!(f.is_nan()),
            other => panic!("expected Real(Some), got {other:?}"),
        }

        // `float` is 8 bytes, so no narrowing check applies at all. The server
        // still has no float encoding for an infinity and rejects it on the
        // wire - that is not this converter's business.
        assert!(convert_fixed(SQL_C_DOUBLE, SQL_DOUBLE, 0, 0, f64::INFINITY).is_ok());
    }

    /// A timezone offset can push the UTC-normalised instant outside the
    /// representable range at either end. This is the one piece of arithmetic in
    /// the temporal path that is not a direct port of msodbcsql, so both ends
    /// are pinned.
    #[test]
    fn a_timezone_offset_can_push_the_instant_out_of_range() {
        let underflow = crate::api::odbc_types::SqlSsTimestampoffsetStruct {
            year: 1,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            fraction: 0,
            timezone_hour: 5,
            timezone_minute: 30,
        };
        let err = convert_fixed(
            SQL_C_SS_TIMESTAMPOFFSET,
            SQL_SS_TIMESTAMPOFFSET,
            0,
            0,
            underflow,
        )
        .unwrap_err();
        assert_eq!(err.diag().state, *b"22007");

        let overflow = crate::api::odbc_types::SqlSsTimestampoffsetStruct {
            year: 9999,
            month: 12,
            day: 31,
            hour: 23,
            minute: 59,
            second: 59,
            fraction: 0,
            timezone_hour: -14,
            timezone_minute: 0,
        };
        let err = convert_fixed(
            SQL_C_SS_TIMESTAMPOFFSET,
            SQL_SS_TIMESTAMPOFFSET,
            0,
            0,
            overflow,
        )
        .unwrap_err();
        assert_eq!(err.diag().state, *b"22007");
    }

    /// Rescaling a literal onto the target scale can exceed `i128` in both
    /// directions. Neither arm is defensive: the mantissa comes from the
    /// application, and the source scale comes from the literal, so both are
    /// unbounded by anything the target declaration says.
    ///
    /// The scale-up `checked_pow` is the one arm that cannot fire - the
    /// exponent is `target_scale - source_scale` and `target_scale <=
    /// SQL_PREC_NUMERIC` (38), so `10^38` always fits. Only the multiply
    /// overflows there.
    #[test]
    fn rescaling_a_decimal_literal_can_overflow_in_either_direction() {
        // 30-digit mantissa scaled up by 10^20 needs ~10^50; i128 holds ~1.7e38.
        let wide = "1".repeat(30);
        let err = convert_decimal(SQL_DECIMAL, 38, 20, &wide).unwrap_err();
        assert_eq!(err.diag().state, *b"22003", "scale-up multiply overflow");

        // Dropping more than 38 fractional digits overflows the divisor. The
        // dropped digit is non-zero, so this is a truncation, not a range
        // error - the same answer a smaller literal gets.
        let deep = format!("0.{}1", "0".repeat(39));
        let err = convert_decimal(SQL_DECIMAL, 38, 0, &deep).unwrap_err();
        assert_eq!(err.diag().state, *b"22001", "scale-down divisor overflow");

        // The same shape with nothing but zeros past the target scale is not a
        // truncation at all - it is exactly zero.
        let zeros = format!("0.{}", "0".repeat(45));
        assert!(convert_decimal(SQL_DECIMAL, 38, 0, &zeros).is_ok());

        let rounded_away = format!("1.{}1", "0".repeat(39));
        let err = convert_decimal(SQL_DECIMAL, 38, 0, &rounded_away).unwrap_err();
        assert_eq!(err.diag().state, *b"22001", "wide decimal fraction");

        let trailing_zeros = format!("0.1{}", "0".repeat(39));
        assert!(convert_decimal(SQL_DECIMAL, 38, 1, &trailing_zeros).is_ok());
    }

    /// Pins the existing Rust error precedence, not reference parity:
    /// a dropped fraction wins over whole-number overflow.
    #[test]
    fn a_dropped_fraction_is_22001_even_when_the_result_also_overflows() {
        let err = convert_decimal(SQL_DECIMAL, 3, 1, "1234.55").unwrap_err();
        assert_eq!(err.diag().state, *b"22001");

        // Without the dropped fraction, the same overflow is `22003`.
        let err = convert_decimal(SQL_DECIMAL, 3, 1, "1234.5").unwrap_err();
        assert_eq!(err.diag().state, *b"22003");
    }

    /// Trailing fraction zeros must not push a literal onto the `f64` path.
    /// They carry no value, but they do count against the exact mantissa, so
    /// `"1" x 38 + ".00"` used to parse as a 40-digit wide decimal and reach
    /// the wire as the nearest double - a different number, reported as
    /// `SQL_SUCCESS`. Asserted by value rather than by `is_ok`, which is what
    /// let the rounding through in the first place.
    #[test]
    fn a_wide_literal_with_trailing_fraction_zeros_is_exact() {
        for digits in [
            "1".repeat(38),
            "12345678901234567890123456789012345678".into(),
        ] {
            let (value, _) = convert_decimal(SQL_DECIMAL, 38, 0, &format!("{digits}.00")).unwrap();
            let SqlType::Decimal(Some(parts)) = value else {
                panic!("expected a decimal for {digits}");
            };
            assert_eq!(
                parts.magnitude(),
                digits.parse::<u128>().unwrap(),
                "{digits}"
            );
            assert_eq!(parts.scale, 0);
            assert!(parts.is_positive);
        }
    }

    /// `ColumnSize` 0 on a decimal is `HY104`, and that matches msodbcsql for
    /// the applications this driver serves. `CheckSqlPrec`
    /// (`sqlcdesc.cpp:11471`) treats 0 as `SQL_PREC_UNLIMITED` and returns
    /// `IDS_S1_104` for a 3.x application; only a 2.x application gets the
    /// silent fix-up to the maximum precision, and 2.x applications are out of
    /// scope. `FixupColumnSizeDecimalDigits` does no fix-up for these types, so
    /// nothing defaults the precision to 18 first.
    #[test]
    fn a_decimal_with_no_declared_precision_is_hy104() {
        for sql_type in [SQL_DECIMAL, SQL_NUMERIC] {
            let err = convert_decimal(sql_type, 0, 0, "1").unwrap_err();
            assert_eq!(err.diag().state, *b"HY104", "sql_type {sql_type}");
        }
    }

    /// A value that is both over-precise and outside the legal offset range is
    /// `22007`: msodbcsql validates the offset where a truncated fraction is
    /// still only a warning, so the offset wins.
    #[test]
    fn an_illegal_offset_outranks_a_dropped_fraction() {
        let dto = crate::api::odbc_types::SqlSsTimestampoffsetStruct {
            year: 2024,
            month: 6,
            day: 15,
            hour: 1,
            minute: 2,
            second: 3,
            fraction: 123_400_000,
            timezone_hour: 15,
            timezone_minute: 0,
        };
        let err =
            convert_fixed(SQL_C_SS_TIMESTAMPOFFSET, SQL_SS_TIMESTAMPOFFSET, 0, 3, dto).unwrap_err();
        assert_eq!(err.diag().state, *b"22007");
    }

    /// `SQLGUID` is little-endian in its first three fields and big-endian in
    /// the last, which is what `Uuid::from_fields` expects. Pinned against a
    /// literal so a field reorder cannot pass.
    #[test]
    fn a_guid_keeps_its_field_layout() {
        let g = SqlGuid {
            data1: 0x0123_4567,
            data2: 0x89AB,
            data3: 0xCDEF,
            data4: [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF],
        };
        let (value, _) = convert_fixed(SQL_C_GUID, SQL_GUID, 0, 0, g).unwrap();
        assert_eq!(
            value,
            SqlType::Uuid(Some(
                Uuid::parse_str("01234567-89ab-cdef-0123-456789abcdef").unwrap()
            ))
        );
    }

    /// The declared precision and scale reach the wire as metadata, and the
    /// value is rescaled to that scale rather than to the literal's own.
    #[test]
    fn a_decimal_literal_is_rescaled_to_the_declared_scale() {
        let (value, meta) = convert_decimal(SQL_DECIMAL, 10, 2, "1.5").unwrap();
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 10, 2, 150)))
        );
        let meta = meta.expect("decimal carries precision and scale");
        assert_eq!((meta.precision, meta.scale), (Some(10), Some(2)));

        // `numeric` differs only in the wire type name.
        let (value, _) = convert_decimal(SQL_NUMERIC, 10, 2, "1.5").unwrap();
        assert_eq!(
            value,
            SqlType::Numeric(Some(DecimalParts::new(true, 10, 2, 150)))
        );

        // Negative, and an integer literal against a non-zero scale.
        let (value, _) = convert_decimal(SQL_DECIMAL, 5, 3, "-2").unwrap();
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(false, 5, 3, 2000)))
        );
    }

    /// Pins the zero-stripping and scale-check behavior cited in
    /// [`decimal_from_text`], unlike `DecimalParts::from_string`'s scale rejection.
    #[test]
    fn a_decimal_fraction_past_the_scale_is_dropped_only_when_zero() {
        let (value, _) = convert_decimal(SQL_DECIMAL, 5, 1, "1.50").unwrap();
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 5, 1, 15)))
        );

        assert_eq!(
            convert_decimal(SQL_DECIMAL, 5, 1, "1.55").unwrap_err(),
            ParamBuildError::StringTruncation
        );
        // Scale 0 is the same rule, and is where "12.0" must still convert.
        let (value, _) = convert_decimal(SQL_DECIMAL, 5, 0, "12.0").unwrap();
        assert_eq!(
            value,
            SqlType::Decimal(Some(DecimalParts::new(true, 5, 0, 12)))
        );
        assert_eq!(
            convert_decimal(SQL_DECIMAL, 5, 0, "12.3").unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    #[test]
    fn decimal_exponent_rounding_is_unchanged_by_the_underflow_fix() {
        assert_eq!(
            convert_decimal(SQL_DECIMAL, 10, 2, "1.235").unwrap_err(),
            ParamBuildError::StringTruncation
        );
        for text in ["1.235e0", "12.35e-1"] {
            let (value, _) = convert_decimal(SQL_DECIMAL, 10, 2, text).unwrap();
            assert_eq!(
                value,
                SqlType::Decimal(Some(DecimalParts::new(true, 10, 2, 124))),
                "{text}"
            );
        }
    }

    /// More integer digits than the declaration holds is a range error, not a
    /// truncation: `decimal(3,0)` cannot carry 1000 however small the mantissa.
    #[test]
    fn a_decimal_past_its_declared_precision_is_22003() {
        assert_eq!(
            convert_decimal(SQL_DECIMAL, 3, 0, "1000").unwrap_err(),
            ParamBuildError::Value(ConvError::OutOfRange)
        );
        // The boundary itself fits.
        assert!(convert_decimal(SQL_DECIMAL, 3, 0, "999").is_ok());
        // Scale eats precision: decimal(3,2) holds 9.99, not 999.
        assert_eq!(
            convert_decimal(SQL_DECIMAL, 3, 2, "10").unwrap_err(),
            ParamBuildError::Value(ConvError::OutOfRange)
        );
        for text in ["1e-999", "-1e-999"] {
            assert_eq!(
                convert_decimal(SQL_DECIMAL, 10, 2, text).unwrap_err(),
                ParamBuildError::Value(ConvError::OutOfRange)
            );
        }
        assert!(convert_decimal(SQL_DECIMAL, 10, 2, "0e-999").is_ok());
    }

    /// An unparseable literal is `22018`, the same state and the same parser the
    /// fetch direction uses.
    #[test]
    fn an_unparseable_decimal_literal_is_22018() {
        for text in ["abc", "", "-", ".", "1.2.3"] {
            assert_eq!(
                convert_decimal(SQL_DECIMAL, 10, 2, text).unwrap_err(),
                ParamBuildError::Value(ConvError::InvalidCharacterValue),
                "text {text:?}"
            );
        }
    }

    /// Binds text as `c_type` against a temporal declaration.
    fn convert_datetime_text(
        c_type: SqlSmallInt,
        sql_type: SqlSmallInt,
        decimal_digits: SqlSmallInt,
        text: &str,
    ) -> Result<TypedValue, ParamBuildError> {
        let mut bytes: Vec<u8> = if c_type == SQL_C_WCHAR {
            text.encode_utf16().flat_map(u16::to_le_bytes).collect()
        } else {
            text.as_bytes().to_vec()
        };
        let mut ind: SqlLen = bytes.len() as SqlLen;
        let mut p = param(c_type, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = sql_type;
        p.decimal_digits = decimal_digits;
        unsafe { bound_param_to_value(&p) }
    }

    /// The AB#47851 shape: mssql-python sends `datetime.time` as isoformat text
    /// with `DecimalDigits` 6, not as a `SQL_C_TYPE_TIME` struct.
    #[test]
    fn a_character_time_literal_binds_as_time() {
        let ticks = 12 * 36_000_000_000u64 + 34 * 600_000_000 + 56 * 10_000_000;
        for c_type in [SQL_C_CHAR, SQL_C_WCHAR] {
            for sql_type in [SQL_TYPE_TIME, SQL_SS_TIME2] {
                let (value, _) =
                    convert_datetime_text(c_type, sql_type, 6, "12:34:56.000000").unwrap();
                match value {
                    SqlType::Time(Some(t)) => assert_eq!(t.time_nanoseconds, ticks),
                    other => panic!("{c_type} -> {sql_type}: expected Time, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn character_date_and_timestamp_literals_bind() {
        let (value, _) = convert_datetime_text(SQL_C_CHAR, SQL_TYPE_DATE, 0, "2024-05-20").unwrap();
        assert!(matches!(value, SqlType::Date(Some(_))));

        let (value, _) =
            convert_datetime_text(SQL_C_CHAR, SQL_TYPE_TIMESTAMP, 3, "2024-05-20 12:34:56.123")
                .unwrap();
        assert!(matches!(value, SqlType::DateTime2(Some(_))));
    }

    /// The target's own rules still apply to a parsed literal: a date target
    /// cannot carry a non-zero time.
    #[test]
    fn a_character_literal_still_obeys_the_target_rules() {
        assert_eq!(
            convert_datetime_text(SQL_C_CHAR, SQL_TYPE_DATE, 0, "2024-05-20 12:00:00").unwrap_err(),
            ParamBuildError::DateTimeFieldOverflow
        );
    }

    /// An unparseable temporal literal is `22018`, matching the decimal row
    /// above and the fetch direction.
    #[test]
    fn an_unparseable_temporal_literal_is_22018() {
        for text in ["abc", "", "25:00:00", "2023-02-31"] {
            assert_eq!(
                convert_datetime_text(SQL_C_CHAR, SQL_TYPE_TIME, 0, text).unwrap_err(),
                ParamBuildError::Value(ConvError::InvalidCharacterValue),
                "text {text:?}"
            );
        }
    }

    /// A separator with no time after it names no time, so it is `22018` on
    /// every target rather than a date-only literal. The time targets rejected
    /// it on `!has_time` alone; `date` and `timestamp` read the date and
    /// ignored the dangling separator, which is why this loops over all five.
    #[test]
    fn a_dangling_separator_is_22018_for_every_temporal_target() {
        for sql_type in [
            SQL_TYPE_DATE,
            SQL_TYPE_TIME,
            SQL_SS_TIME2,
            SQL_TYPE_TIMESTAMP,
            SQL_SS_TIMESTAMPOFFSET,
        ] {
            assert_eq!(
                convert_datetime_text(SQL_C_CHAR, sql_type, 0, "2024-05-20T").unwrap_err(),
                ParamBuildError::Value(ConvError::InvalidCharacterValue),
                "sql_type {sql_type}"
            );
        }
    }

    /// Both character C types must reach the same value on every temporal
    /// target; a difference by width would be a defect in the decode.
    #[test]
    fn both_character_widths_reach_the_same_temporal_value() {
        for (sql_type, digits, text) in [
            (SQL_TYPE_DATE, 0, "2024-05-20"),
            (SQL_TYPE_TIME, 6, "12:34:56.123456"),
            (SQL_SS_TIME2, 7, "12:34:56.1234567"),
            (SQL_TYPE_TIMESTAMP, 3, "2024-05-20 12:34:56.123"),
            (SQL_SS_TIMESTAMPOFFSET, 0, "2024-05-20 12:34:56+05:30"),
        ] {
            let narrow = convert_datetime_text(SQL_C_CHAR, sql_type, digits, text).unwrap();
            let wide = convert_datetime_text(SQL_C_WCHAR, sql_type, digits, text).unwrap();
            assert_eq!(narrow.0, wide.0, "{sql_type} from {text:?}");
        }
    }

    /// The offset is folded into the wire value the same way the struct path
    /// folds it, so a literal and a `SQL_SS_TIMESTAMPOFFSET_STRUCT` naming the
    /// same instant cannot disagree.
    #[test]
    fn a_character_datetimeoffset_literal_keeps_its_offset() {
        let (value, _) = convert_datetime_text(
            SQL_C_CHAR,
            SQL_SS_TIMESTAMPOFFSET,
            0,
            "2024-05-20 12:34:56+05:30",
        )
        .unwrap();
        match value {
            SqlType::DateTimeOffset(Some(v)) => {
                assert_eq!(v.offset, 5 * 60 + 30);
                // 12:34:56 local at +05:30 is 07:04:56 UTC on the wire.
                let ticks = 7 * 36_000_000_000u64 + 4 * 600_000_000 + 56 * 10_000_000;
                assert_eq!(v.datetime2.time.time_nanoseconds, ticks);
            }
            other => panic!("expected DateTimeOffset, got {other:?}"),
        }
    }

    /// A literal with no offset against a `datetimeoffset` target takes
    /// `+00:00` rather than failing for want of one, matching
    /// `CAST('2024-05-20 12:34:56' AS datetimeoffset)`. The wall clock is
    /// already UTC then, so nothing is folded.
    #[test]
    fn a_character_datetimeoffset_literal_without_an_offset_defaults_to_utc() {
        let (value, _) =
            convert_datetime_text(SQL_C_CHAR, SQL_SS_TIMESTAMPOFFSET, 0, "2024-05-20 12:34:56")
                .unwrap();
        match value {
            SqlType::DateTimeOffset(Some(v)) => {
                assert_eq!(v.offset, 0);
                let ticks = 12 * 36_000_000_000u64 + 34 * 600_000_000 + 56 * 10_000_000;
                assert_eq!(v.datetime2.time.time_nanoseconds, ticks);
                assert_eq!(
                    v.datetime2.days,
                    u32::try_from(days_since_0001_from_civil(2024, 5, 20).unwrap()).unwrap()
                );
            }
            other => panic!("expected DateTimeOffset, got {other:?}"),
        }
    }

    /// `DecimalDigits` bounds the value even though the declaration is always at
    /// maximum scale, exactly as it does for the struct path.
    #[test]
    fn a_character_fraction_past_the_declared_scale_is_22008() {
        assert_eq!(
            convert_datetime_text(SQL_C_CHAR, SQL_TYPE_TIME, 3, "12:34:56.1234567").unwrap_err(),
            ParamBuildError::DateTimeFieldOverflow
        );
        // A dropped zero is silent, so the same scale accepts the padded form.
        assert!(convert_datetime_text(SQL_C_CHAR, SQL_TYPE_TIME, 3, "12:34:56.1230000").is_ok());
    }

    /// A fraction finer than the 100 ns wire tick cannot be carried whatever the
    /// declared scale says.
    #[test]
    fn a_sub_tick_character_fraction_is_22008() {
        assert_eq!(
            convert_datetime_text(SQL_C_CHAR, SQL_TYPE_TIME, 7, "12:34:56.123456789").unwrap_err(),
            ParamBuildError::DateTimeFieldOverflow
        );
    }

    /// A timestamp target needs a date; a time-only literal has none to supply.
    ///
    /// **Diverges from msodbcsql**, which fills the current local date and
    /// succeeds (`ParseDateTime`, `sqlccnvt.cpp:4776-4798`). Needs a
    /// platform-specific local-date helper, tracked by AB#47247.
    ///
    /// The state is `22018`, not the `22007` the struct path reports: the
    /// source is character, and `CVT_CAST_ERROR` is `IDS_22_005`
    /// (`sqlcprot.h:956`).
    #[test]
    fn a_time_only_literal_cannot_fill_a_timestamp() {
        for sql_type in [SQL_TYPE_TIMESTAMP, SQL_SS_TIMESTAMPOFFSET] {
            assert_eq!(
                convert_datetime_text(SQL_C_CHAR, sql_type, 0, "12:34:56").unwrap_err(),
                ParamBuildError::Value(ConvError::InvalidCharacterValue),
                "target {sql_type}"
            );
        }
    }

    /// The mirror case: a date-only literal has no time for a `time` target.
    /// This one is parity - msodbcsql answers `CVT_CAST_ERROR` for exactly this
    /// pairing (`sqlccnvt.cpp:4801-4806`).
    #[test]
    fn a_date_only_literal_cannot_fill_a_time_target() {
        for sql_type in [SQL_TYPE_TIME, SQL_SS_TIME2] {
            assert_eq!(
                convert_datetime_text(SQL_C_CHAR, sql_type, 0, "2024-05-20").unwrap_err(),
                ParamBuildError::Value(ConvError::InvalidCharacterValue),
                "target {sql_type}"
            );
        }
    }

    /// A full timestamp into a `time` target keeps the time and drops the date
    /// silently - no date check exists on that arm. Pinned because a reader
    /// will assume the asymmetry with the `date` target (which reports `22008`
    /// for a non-zero time) is a bug rather than the intended shape.
    #[test]
    fn a_timestamp_literal_into_a_time_target_drops_the_date() {
        let ticks = 12 * 36_000_000_000u64 + 34 * 600_000_000 + 56 * 10_000_000;
        for sql_type in [SQL_TYPE_TIME, SQL_SS_TIME2] {
            let (value, _) =
                convert_datetime_text(SQL_C_CHAR, sql_type, 0, "2024-05-20 12:34:56").unwrap();
            match value {
                SqlType::Time(Some(t)) => assert_eq!(t.time_nanoseconds, ticks),
                other => panic!("{sql_type}: expected Time, got {other:?}"),
            }
        }
    }

    /// A valid offset is folded into the value for every target that is not
    /// `datetimeoffset`, matching msodbcsql's `ParseDateTime`
    /// (`sqlccnvt.cpp:4820-4849`, `TOSERVER`). Keeping the local wall clock
    /// would send a different instant than the caller wrote.
    #[test]
    fn a_valid_offset_is_folded_to_utc_for_non_offset_targets() {
        // 12:34:56+05:30 is 07:04:56 UTC on the same day.
        let utc = 7 * 36_000_000_000u64 + 4 * 600_000_000 + 56 * 10_000_000;
        let (value, _) = convert_datetime_text(
            SQL_C_CHAR,
            SQL_TYPE_TIMESTAMP,
            0,
            "2024-05-20 12:34:56+05:30",
        )
        .unwrap();
        match value {
            SqlType::DateTime2(Some(v)) => {
                assert_eq!(v.time.time_nanoseconds, utc);
                assert_eq!(
                    v.days,
                    u32::try_from(days_since_0001_from_civil(2024, 5, 20).unwrap()).unwrap()
                );
            }
            other => panic!("expected DateTime2, got {other:?}"),
        }

        // The time targets keep only the folded time.
        for sql_type in [SQL_TYPE_TIME, SQL_SS_TIME2] {
            let (value, _) =
                convert_datetime_text(SQL_C_CHAR, sql_type, 0, "2024-05-20 12:34:56+05:30")
                    .unwrap();
            match value {
                SqlType::Time(Some(t)) => assert_eq!(t.time_nanoseconds, utc, "{sql_type}"),
                other => panic!("{sql_type}: expected Time, got {other:?}"),
            }
        }
    }

    /// The fold can move the value onto the previous or next day, which the
    /// wall-clock reading could never do.
    #[test]
    fn folding_an_offset_can_cross_a_date_boundary() {
        let (value, _) = convert_datetime_text(
            SQL_C_CHAR,
            SQL_TYPE_TIMESTAMP,
            0,
            "2024-05-20 01:00:00+05:30",
        )
        .unwrap();
        match value {
            SqlType::DateTime2(Some(v)) => {
                // 01:00+05:30 is 19:30 UTC on 2024-05-19.
                assert_eq!(
                    v.days,
                    u32::try_from(days_since_0001_from_civil(2024, 5, 19).unwrap()).unwrap()
                );
                assert_eq!(
                    v.time.time_nanoseconds,
                    19 * 36_000_000_000u64 + 30 * 600_000_000
                );
            }
            other => panic!("expected DateTime2, got {other:?}"),
        }

        // A negative offset moves the other way: 23:00 - (-05:30) is 04:30 on
        // 2024-05-21.
        let (value, _) = convert_datetime_text(
            SQL_C_CHAR,
            SQL_TYPE_TIMESTAMP,
            0,
            "2024-05-20 23:00:00-05:30",
        )
        .unwrap();
        match value {
            SqlType::DateTime2(Some(v)) => {
                assert_eq!(
                    v.days,
                    u32::try_from(days_since_0001_from_civil(2024, 5, 21).unwrap()).unwrap()
                );
                assert_eq!(
                    v.time.time_nanoseconds,
                    4 * 36_000_000_000u64 + 30 * 600_000_000
                );
            }
            other => panic!("expected DateTime2, got {other:?}"),
        }

        // A fold that leaves the representable range is a failed cast, at
        // either end of it. `SQL_TYPE_TIME` discards the date, so it is the
        // only target where the fold's own range guard — rather than the
        // target's date conversion — is what rejects the value.
        for target in [SQL_TYPE_TIMESTAMP, SQL_TYPE_TIME] {
            assert_eq!(
                convert_datetime_text(SQL_C_CHAR, target, 0, "9999-12-31 23:59:59-05:30")
                    .unwrap_err(),
                ParamBuildError::Value(ConvError::InvalidCharacterValue),
                "{target}"
            );
            assert_eq!(
                convert_datetime_text(SQL_C_CHAR, target, 0, "0001-01-01 00:00:00+05:30")
                    .unwrap_err(),
                ParamBuildError::Value(ConvError::InvalidCharacterValue),
                "{target}"
            );
        }
    }

    /// Folding runs before the target's own rules, so an offset that moves a
    /// midnight literal off midnight makes it unrepresentable as a `date`.
    #[test]
    fn folding_an_offset_can_make_a_date_target_overflow() {
        assert_eq!(
            convert_datetime_text(SQL_C_CHAR, SQL_TYPE_DATE, 0, "2024-05-20 00:00:00+05:30")
                .unwrap_err(),
            ParamBuildError::DateTimeFieldOverflow
        );
        // A zero offset moves nothing, so the same literal still converts.
        assert!(
            convert_datetime_text(SQL_C_CHAR, SQL_TYPE_DATE, 0, "2024-05-20 00:00:00+00:00")
                .is_ok()
        );
    }

    /// The fraction is carried across the fold rather than rebuilt, so a
    /// sub-tick fraction still reaches the scale check.
    #[test]
    fn folding_an_offset_preserves_the_fraction() {
        assert_eq!(
            convert_datetime_text(
                SQL_C_CHAR,
                SQL_TYPE_TIMESTAMP,
                7,
                "2024-05-20 12:34:56.123456789+05:30"
            )
            .unwrap_err(),
            ParamBuildError::DateTimeFieldOverflow
        );
    }

    /// A date-only literal into a timestamp is midnight, not an error - the
    /// missing time component is zero rather than absent.
    #[test]
    fn a_date_only_literal_fills_a_timestamp_at_midnight() {
        let (value, _) =
            convert_datetime_text(SQL_C_CHAR, SQL_TYPE_TIMESTAMP, 0, "2024-05-20").unwrap();
        match value {
            SqlType::DateTime2(Some(v)) => assert_eq!(v.time.time_nanoseconds, 0),
            other => panic!("expected DateTime2, got {other:?}"),
        }
    }

    /// Both separators and a padded-to-scale fraction are the forms mssql-python
    /// actually emits, so they are pinned rather than left to the parser tests.
    #[test]
    fn the_consumer_literal_forms_convert() {
        for text in [
            "2024-05-20 12:34:56.123000",
            "2024-05-20T12:34:56.123000",
            "2024-05-20 12:34:56",
        ] {
            assert!(
                convert_datetime_text(SQL_C_CHAR, SQL_TYPE_TIMESTAMP, 6, text).is_ok(),
                "text {text:?}"
            );
        }
    }

    /// An out-of-range offset fails the literal for *every* temporal target,
    /// not just the one that inspects the offset. The non-offset targets
    /// discard it, so without this the malformed text would convert silently.
    #[test]
    fn an_out_of_range_offset_is_rejected_for_every_temporal_target() {
        for sql_type in [
            SQL_TYPE_DATE,
            SQL_TYPE_TIME,
            SQL_SS_TIME2,
            SQL_TYPE_TIMESTAMP,
            SQL_SS_TIMESTAMPOFFSET,
        ] {
            for text in [
                "2024-05-20 00:00:00+14:30",
                "2024-05-20 00:00:00+14:01",
                "2024-05-20 00:00:00-14:30",
            ] {
                assert_eq!(
                    convert_datetime_text(SQL_C_CHAR, sql_type, 0, text).unwrap_err(),
                    ParamBuildError::Value(ConvError::InvalidCharacterValue),
                    "{sql_type} accepted {text:?}"
                );
            }
            // The boundary itself stays legal. The literal folds *to* midnight
            // so the `date` target has no time left to reject.
            assert!(
                convert_datetime_text(SQL_C_CHAR, sql_type, 0, "2024-05-20 14:00:00+14:00").is_ok(),
                "{sql_type} rejected +14:00"
            );
        }
    }

    /// A NULL temporal parameter is typed from `ParameterType` alone and never
    /// reaches the parser, so an unparseable buffer behind a NULL indicator is
    /// still a NULL rather than `22018`.
    #[test]
    fn a_null_character_temporal_parameter_stays_null() {
        let mut ind: SqlLen = SQL_NULL_DATA;
        let mut p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_TYPE_TIME;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        assert!(matches!(value, SqlType::Time(None)));
    }

    /// `decimal` rejects a zero precision before the value is even parsed, so a
    /// defaulted binding that leaves `ColumnSize` at 0 is `HY104` rather than a
    /// silently mis-declared parameter.
    #[test]
    fn a_zero_precision_decimal_is_rejected() {
        assert_eq!(
            convert_decimal(SQL_DECIMAL, 0, 0, "1").unwrap_err(),
            ParamBuildError::InvalidParameterSize(0)
        );
        assert_eq!(
            convert_decimal(SQL_DECIMAL, 5, 6, "1").unwrap_err(),
            ParamBuildError::InvalidDecimalDigits(6)
        );
    }

    /// A date struct becomes a day count on the same 0001-01-01 axis the fetch
    /// direction reads, so the two share one calendar.
    #[test]
    fn a_date_struct_becomes_a_day_count() {
        let (value, meta) =
            convert_fixed(SQL_C_TYPE_DATE, SQL_TYPE_DATE, 0, 0, date_struct(1, 1, 1)).unwrap();
        assert_eq!(value, SqlType::Date(Some(SqlDate::create(0).unwrap())));
        assert!(meta.is_none());

        let (value, _) = convert_fixed(
            SQL_C_TYPE_DATE,
            SQL_TYPE_DATE,
            0,
            0,
            date_struct(9999, 12, 31),
        )
        .unwrap();
        assert_eq!(
            value,
            SqlType::Date(Some(SqlDate::create(MAX_DAYS_SINCE_0001 as u32).unwrap()))
        );

        // A leap day exists in 2024 and the count is one past 28 February.
        let (leap, _) = convert_fixed(
            SQL_C_TYPE_DATE,
            SQL_TYPE_DATE,
            0,
            0,
            date_struct(2024, 2, 29),
        )
        .unwrap();
        let (prev, _) = convert_fixed(
            SQL_C_TYPE_DATE,
            SQL_TYPE_DATE,
            0,
            0,
            date_struct(2024, 2, 28),
        )
        .unwrap();
        match (leap, prev) {
            (SqlType::Date(Some(a)), SqlType::Date(Some(b))) => {
                assert_eq!(a.get_days(), b.get_days() + 1)
            }
            other => panic!("expected two dates, got {other:?}"),
        }
    }

    /// Exactly msodbcsql's `ValidateDateStruct` (`sqlccnvt.cpp:8821`), which
    /// answers `CVT_DT_ERROR` = `IDS_22_007_00`. The month-length and leap-year
    /// arms are the ones plain day arithmetic would silently roll over.
    #[test]
    fn an_impossible_date_is_22007() {
        let cases = [
            (0i16, 1u16, 1u16), // year below 1
            (10000, 1, 1),      // year above 9999
            (2024, 0, 1),       // month 0
            (2024, 13, 1),      // month 13
            (2024, 1, 0),       // day 0
            (2024, 1, 32),      // past a 31-day month
            (2024, 4, 31),      // past a 30-day month
            (2023, 2, 29),      // 29 February in a common year
            (2024, 2, 30),      // 30 February in a leap year
            (1900, 2, 29),      // 1900 is not a leap year
        ];
        for (y, m, d) in cases {
            assert_eq!(
                convert_fixed(SQL_C_TYPE_DATE, SQL_TYPE_DATE, 0, 0, date_struct(y, m, d))
                    .unwrap_err(),
                ParamBuildError::InvalidDateTime,
                "{y}-{m}-{d}"
            );
        }
        // 2000 *is* a leap year - the 400-year rule, the opposite of 1900.
        assert!(
            convert_fixed(
                SQL_C_TYPE_DATE,
                SQL_TYPE_DATE,
                0,
                0,
                date_struct(2000, 2, 29)
            )
            .is_ok()
        );
    }

    /// A `date` target drops the time, which is only lossless at midnight.
    #[test]
    fn a_timestamp_with_a_time_component_cannot_become_a_date() {
        assert_eq!(
            convert_fixed(
                SQL_C_TYPE_TIMESTAMP,
                SQL_TYPE_DATE,
                0,
                0,
                timestamp_struct(2024, 1, 1, 12, 0, 0, 0)
            )
            .unwrap_err(),
            ParamBuildError::DateTimeFieldOverflow
        );
        assert!(
            convert_fixed(
                SQL_C_TYPE_TIMESTAMP,
                SQL_TYPE_DATE,
                0,
                0,
                timestamp_struct(2024, 1, 1, 0, 0, 0, 0)
            )
            .is_ok()
        );
    }

    /// `ValidateTimeStruct` (`sqlccnvt.cpp:8844`) bounds each component
    /// separately and answers `CVT_TM_ERROR` = `IDS_22_007_01`. Note 60 seconds
    /// is rejected: there is no leap-second allowance.
    #[test]
    fn an_impossible_time_is_22007() {
        let cases = [
            (24u16, 0u16, 0u16, 0u32),
            (0, 60, 0, 0),
            (0, 0, 60, 0),
            (0, 0, 0, 1_000_000_000),
        ];
        for (h, mi, s, f) in cases {
            let value = crate::api::odbc_types::SqlSsTime2Struct {
                hour: h,
                minute: mi,
                second: s,
                fraction: f,
            };
            assert_eq!(
                convert_fixed(SQL_C_SS_TIME2, SQL_SS_TIME2, 0, 7, value).unwrap_err(),
                ParamBuildError::InvalidDateTime,
                "{h}:{mi}:{s}.{f}"
            );
        }
    }

    /// The declared scale bounds the fraction, and a dropped non-zero digit is
    /// `22008` whatever the target.
    ///
    /// Measured, not derived: `ParamToSQLType` reads as though only the
    /// timestamp family gets `IDS_22_008` (`sqlcfunc.cpp:3357`), but retail
    /// 18.6.2.1 answers it for `time` and `datetimeoffset` too.
    #[test]
    fn a_fraction_past_the_declared_scale_is_rejected_unless_zero() {
        // Scale 3 carries milliseconds; 100 ns ticks below that must be zero.
        let ok = crate::api::odbc_types::SqlSsTime2Struct {
            hour: 1,
            minute: 2,
            second: 3,
            fraction: 123_000_000,
        };
        assert!(convert_fixed(SQL_C_SS_TIME2, SQL_SS_TIME2, 0, 3, ok).is_ok());

        let lossy = crate::api::odbc_types::SqlSsTime2Struct {
            fraction: 123_400_000,
            ..ok
        };
        let err = convert_fixed(SQL_C_SS_TIME2, SQL_SS_TIME2, 0, 3, lossy).unwrap_err();
        assert_eq!(err, ParamBuildError::DateTimeFieldOverflow);
        assert_eq!(err.diag().state, *b"22008");

        let sub_tick = crate::api::odbc_types::SqlSsTime2Struct {
            fraction: 123_000_001,
            ..ok
        };
        let err = convert_fixed(SQL_C_SS_TIME2, SQL_SS_TIME2, 0, 7, sub_tick).unwrap_err();
        assert_eq!(err.diag().state, *b"22008");

        let ts = timestamp_struct(2024, 6, 15, 1, 2, 3, 123_400_000);
        let err = convert_fixed(SQL_C_TYPE_TIMESTAMP, SQL_TYPE_TIMESTAMP, 0, 3, ts).unwrap_err();
        assert_eq!(err.diag().state, *b"22008");

        let dto = crate::api::odbc_types::SqlSsTimestampoffsetStruct {
            year: 2024,
            month: 6,
            day: 15,
            hour: 1,
            minute: 2,
            second: 3,
            fraction: 123_400_000,
            timezone_hour: 0,
            timezone_minute: 0,
        };
        let err =
            convert_fixed(SQL_C_SS_TIMESTAMPOFFSET, SQL_SS_TIMESTAMPOFFSET, 0, 3, dto).unwrap_err();
        assert_eq!(err.diag().state, *b"22008");
    }

    /// The struct is local wall clock and the wire is UTC, so the offset is
    /// subtracted on the way out - the mirror of what `extract_datetime_parts`
    /// adds back on the way in.
    #[test]
    fn a_timestampoffset_is_sent_as_utc() {
        let value = crate::api::odbc_types::SqlSsTimestampoffsetStruct {
            year: 2024,
            month: 6,
            day: 15,
            hour: 12,
            minute: 30,
            second: 0,
            fraction: 0,
            timezone_hour: 5,
            timezone_minute: 30,
        };
        let (built, meta) = convert_fixed(
            SQL_C_SS_TIMESTAMPOFFSET,
            SQL_SS_TIMESTAMPOFFSET,
            0,
            0,
            value,
        )
        .unwrap();
        assert_eq!(meta.and_then(|m| m.scale), Some(MAX_DATETIME_SCALE));
        match built {
            SqlType::DateTimeOffset(Some(dto)) => {
                assert_eq!(dto.offset, 330);
                // 12:30 local at +05:30 is 07:00 UTC on the same day.
                assert_eq!(dto.datetime2.time.time_nanoseconds, 7 * 36_000_000_000);
                let expected_days = days_since_0001_from_civil(2024, 6, 15).unwrap() as u32;
                assert_eq!(dto.datetime2.days, expected_days);
            }
            other => panic!("expected DateTimeOffset(Some), got {other:?}"),
        }
    }

    /// A negative offset borrows a day rather than producing a negative
    /// time-of-day, which is the case Euclidean division exists for here.
    #[test]
    fn a_negative_offset_borrows_a_day() {
        let value = crate::api::odbc_types::SqlSsTimestampoffsetStruct {
            year: 2024,
            month: 6,
            day: 15,
            hour: 1,
            minute: 0,
            second: 0,
            fraction: 0,
            timezone_hour: -5,
            timezone_minute: 0,
        };
        let (built, _) = convert_fixed(
            SQL_C_SS_TIMESTAMPOFFSET,
            SQL_SS_TIMESTAMPOFFSET,
            0,
            0,
            value,
        )
        .unwrap();
        match built {
            SqlType::DateTimeOffset(Some(dto)) => {
                assert_eq!(dto.offset, -300);
                // 01:00 at -05:00 is 06:00 UTC the same day, not the day before.
                assert_eq!(dto.datetime2.time.time_nanoseconds, 6 * 36_000_000_000);
                assert_eq!(
                    dto.datetime2.days,
                    days_since_0001_from_civil(2024, 6, 15).unwrap() as u32
                );
            }
            other => panic!("expected DateTimeOffset(Some), got {other:?}"),
        }
    }

    /// `IsValidTimezoneOffsetValue` (`dataconv.cpp:118`) rejects components that
    /// disagree in sign, even when the total is legal. Checking only the total
    /// would accept `+5h -30m` as +04:30.
    #[test]
    fn a_mixed_sign_timezone_offset_is_rejected() {
        assert!(!is_valid_timezone_offset(5, -30));
        assert!(!is_valid_timezone_offset(-5, 30));
        // Same totals, consistent signs, both legal.
        assert!(is_valid_timezone_offset(4, 30));
        assert!(is_valid_timezone_offset(-4, -30));
        // Bounds: +/-14:00 exactly is legal, one minute past is not.
        assert!(is_valid_timezone_offset(14, 0));
        assert!(is_valid_timezone_offset(-14, 0));
        assert!(!is_valid_timezone_offset(14, 1));
        assert!(!is_valid_timezone_offset(15, 0));
        // A minute component of its own cannot exceed 59.
        assert!(!is_valid_timezone_offset(0, 60));
        assert!(is_valid_timezone_offset(0, 59));
        // Both mixed-sign guards require a strictly non-zero hour
        // (`dataconv.cpp:128-129`), so a zero hour with a negative minute is a
        // legal -00:30 rather than a sign disagreement.
        assert!(is_valid_timezone_offset(0, -30));
        assert!(!is_valid_timezone_offset(-14, -1));
    }

    /// `ValidateTimeStruct` bounds the fraction field itself
    /// (`sqlccnvt.cpp:8852`), so a value past one second is `22007` before any
    /// scale check runs.
    ///
    /// msodbcsql's own corpus value for this is
    /// `{10, 10, 12, 1233111111}` (`KatmaiDatetimeODBC.cpp:12253`), but its test
    /// asserts `22008` because it binds through `SQL_C_BINARY` (`:12358`), which
    /// skips `ValidateTimeStruct` entirely. The state depends on the C type - do
    /// not copy their expected value for a native binding.
    #[test]
    fn a_fraction_past_one_second_is_22007() {
        let t2 = crate::api::odbc_types::SqlSsTime2Struct {
            hour: 10,
            minute: 10,
            second: 12,
            fraction: 1_233_111_111,
        };
        let err = convert_fixed(SQL_C_SS_TIME2, SQL_SS_TIME2, 0, 7, t2).unwrap_err();
        assert_eq!(err.diag().state, *b"22007");
    }

    /// The edges themselves have to work, not just fail one past them.
    #[test]
    fn the_maximum_representable_values_convert() {
        let t2 = crate::api::odbc_types::SqlSsTime2Struct {
            hour: 23,
            minute: 59,
            second: 59,
            fraction: 999_999_900,
        };
        assert!(convert_fixed(SQL_C_SS_TIME2, SQL_SS_TIME2, 0, 7, t2).is_ok());

        let ts = timestamp_struct(9999, 12, 31, 23, 59, 59, 999_999_900);
        assert!(convert_fixed(SQL_C_TYPE_TIMESTAMP, SQL_TYPE_TIMESTAMP, 0, 7, ts).is_ok());

        let floor = timestamp_struct(1, 1, 1, 0, 0, 0, 0);
        assert!(convert_fixed(SQL_C_TYPE_TIMESTAMP, SQL_TYPE_TIMESTAMP, 0, 7, floor).is_ok());
    }

    /// An offset that normalises to exactly the minimum instant is in range.
    /// `0001-01-01 05:45:00 +05:45` is UTC `0001-01-01 00:00:00` - the floor
    /// itself, not one past it, and the shape an off-by-one would break.
    #[test]
    fn an_offset_landing_exactly_on_the_floor_is_in_range() {
        let dto = crate::api::odbc_types::SqlSsTimestampoffsetStruct {
            year: 1,
            month: 1,
            day: 1,
            hour: 5,
            minute: 45,
            second: 0,
            fraction: 0,
            timezone_hour: 5,
            timezone_minute: 45,
        };
        assert!(convert_fixed(SQL_C_SS_TIMESTAMPOFFSET, SQL_SS_TIMESTAMPOFFSET, 0, 7, dto).is_ok());
    }

    /// An out-of-range offset reaches the application as `22007`, the same state
    /// as an impossible date.
    #[test]
    fn an_out_of_range_offset_is_22007() {
        let value = crate::api::odbc_types::SqlSsTimestampoffsetStruct {
            year: 2024,
            month: 6,
            day: 15,
            hour: 12,
            minute: 0,
            second: 0,
            fraction: 0,
            timezone_hour: 15,
            timezone_minute: 0,
        };
        assert_eq!(
            convert_fixed(
                SQL_C_SS_TIMESTAMPOFFSET,
                SQL_SS_TIMESTAMPOFFSET,
                0,
                0,
                value
            )
            .unwrap_err(),
            ParamBuildError::InvalidDateTime
        );
    }

    /// `time` and its SS spelling are one wire type, so both C spellings reach
    /// both SQL spellings and produce the same value.
    #[test]
    fn the_two_time_spellings_are_interchangeable() {
        let ss = crate::api::odbc_types::SqlSsTime2Struct {
            hour: 13,
            minute: 45,
            second: 30,
            fraction: 0,
        };
        let plain = crate::api::odbc_types::SqlTimeStruct {
            hour: 13,
            minute: 45,
            second: 30,
        };
        let expected = 13 * 36_000_000_000u64 + 45 * 600_000_000 + 30 * 10_000_000;
        for sql_type in [SQL_TYPE_TIME, SQL_SS_TIME2] {
            let (a, _) = convert_fixed(SQL_C_SS_TIME2, sql_type, 0, 0, ss).unwrap();
            let (b, _) = convert_fixed(SQL_C_TYPE_TIME, sql_type, 0, 0, plain).unwrap();
            assert_eq!(a, b, "sql_type {sql_type}");
            match a {
                SqlType::Time(Some(t)) => assert_eq!(t.time_nanoseconds, expected),
                other => panic!("expected Time(Some), got {other:?}"),
            }
        }
    }

    /// `SQL_TIME_STRUCT` has no fractional field, so the plain C spelling can
    /// never carry one - the fraction is zero by construction rather than
    /// dropped. The declaration is still the maximum scale, as measured.
    #[test]
    fn the_plain_time_struct_carries_no_fraction() {
        let plain = crate::api::odbc_types::SqlTimeStruct {
            hour: 0,
            minute: 0,
            second: 1,
        };
        // Scale 0 would reject any non-zero fraction; this converts, so there is
        // none to reject.
        let (value, _) = convert_fixed(SQL_C_TYPE_TIME, SQL_TYPE_TIME, 0, 0, plain).unwrap();
        assert_eq!(
            value,
            SqlType::Time(Some(SqlTime {
                time_nanoseconds: 10_000_000,
                scale: MAX_DATETIME_SCALE
            }))
        );
    }

    /// `xml` takes the UTF-16 payload straight through, and a narrow buffer is
    /// transcoded to reach it.
    #[test]
    fn xml_takes_utf16_from_either_character_c_type() {
        let mut wide: Vec<u8> = "<a/>".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut ind: SqlLen = wide.len() as SqlLen;
        let mut p = param(SQL_C_WCHAR, wide.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_XML;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::Xml(Some(x)) => assert_eq!(x.as_string(), "<a/>"),
            other => panic!("expected Xml(Some), got {other:?}"),
        }

        let mut narrow = b"<a/>".to_vec();
        let mut ind: SqlLen = narrow.len() as SqlLen;
        let mut p = param(SQL_C_CHAR, narrow.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_XML;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::Xml(Some(x)) => assert_eq!(x.as_string(), "<a/>"),
            other => panic!("expected Xml(Some), got {other:?}"),
        }
    }

    #[test]
    fn json_input_preserves_utf8_and_ignores_column_size() {
        let expected = "{\"v\":\"\u{e9}\u{1f600}\",\"nul\":\"\\u0000\"}";
        for (c_type, mut bytes) in [
            (SQL_C_CHAR, expected.as_bytes().to_vec()),
            (SQL_C_BINARY, expected.as_bytes().to_vec()),
            (
                SQL_C_WCHAR,
                expected.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            ),
        ] {
            let mut length = SqlLen::try_from(bytes.len()).unwrap();
            let mut binding = param(c_type, bytes.as_mut_ptr().cast(), &mut length);
            binding.sql_type = SQL_SS_JSON;
            binding.column_size = 1;
            assert_eq!(
                unsafe { bound_param_to_value(&binding) }.unwrap().0,
                SqlType::Json(Some(SqlJson::new(expected.as_bytes().to_vec())))
            );
            let (rpc, _) =
                unsafe { bound_param_to_rpc(Some("@P1".into()), &binding, None, false) }.unwrap();
            assert_eq!(
                mssql_tds::test_client_support::rpc_parameter_declaration(&rpc).unwrap(),
                "json"
            );
        }
    }

    #[test]
    fn json_null_and_output_only_never_read_value_buffers() {
        for c_type in [SQL_C_CHAR, SQL_C_WCHAR, SQL_C_BINARY] {
            let mut indicator = SQL_NULL_DATA;
            let mut binding = param(c_type, std::ptr::null_mut(), &mut indicator);
            binding.sql_type = SQL_SS_JSON;
            assert_eq!(
                unsafe { bound_param_to_value(&binding) }.unwrap().0,
                SqlType::Json(None)
            );
            binding.input_output_type = crate::api::odbc_types::SQL_PARAM_OUTPUT;
            unsafe { binding.strlen_or_ind_ptr.write_unaligned(123) };
            assert_eq!(
                unsafe { bound_param_to_value(&binding) }.unwrap().0,
                SqlType::Json(None)
            );
        }
    }

    #[test]
    fn json_input_uses_client_code_page_and_preserves_utf8_client_bytes() {
        let cp1252 = ClientEncoding::for_code_page(1252).unwrap();
        let mut bytes = b"{\"v\":\"\xe9\"}".to_vec();
        let mut length = SqlLen::try_from(bytes.len()).unwrap();
        let mut binding = param(SQL_C_CHAR, bytes.as_mut_ptr().cast(), &mut length);
        binding.sql_type = SQL_SS_JSON;
        assert_eq!(
            unsafe { bound_param_to_value_encoded(&binding, None, cp1252) }
                .unwrap()
                .0
                .0,
            SqlType::Json(Some(SqlJson::new("{\"v\":\"\u{e9}\"}".as_bytes().to_vec())))
        );
        bytes = vec![0xc3];
        binding.parameter_value_ptr = bytes.as_mut_ptr().cast();
        unsafe { binding.strlen_or_ind_ptr.write_unaligned(1) };
        assert_eq!(
            unsafe { bound_param_to_value(&binding) }.unwrap().0,
            SqlType::Json(Some(SqlJson::new(vec![0xc3])))
        );
        binding.c_type = SQL_C_WCHAR;
        assert_eq!(
            unsafe { bound_param_to_value(&binding) }.unwrap_err(),
            ParamBuildError::InvalidBufferLength
        );
        binding.c_type = SQL_C_BINARY;
        assert_eq!(
            unsafe { bound_param_to_value(&binding) }.unwrap().0,
            SqlType::Json(Some(SqlJson::new(vec![0xc3])))
        );
    }

    #[test]
    fn json_bound_code_page_tail_is_not_replaced() {
        let encoding = ClientEncoding::for_code_page(932).unwrap();
        for mut bytes in [vec![0x82], b"[1]\x82".to_vec()] {
            let mut length = SqlLen::try_from(bytes.len()).unwrap();
            let mut binding = param(SQL_C_CHAR, bytes.as_mut_ptr().cast(), &mut length);
            binding.sql_type = SQL_SS_JSON;
            let error =
                unsafe { bound_param_to_value_encoded(&binding, None, encoding) }.unwrap_err();
            assert_eq!(
                error,
                ParamBuildError::Value(ConvError::InvalidCharacterValue)
            );
            assert_eq!(error.diag().state, SQLSTATE_22018);
        }
        let mut bytes = *b"[\"\x82\xa0\"]";
        let mut length = SqlLen::try_from(bytes.len()).unwrap();
        let mut binding = param(SQL_C_CHAR, bytes.as_mut_ptr().cast(), &mut length);
        binding.sql_type = SQL_SS_JSON;
        assert_eq!(
            unsafe { bound_param_to_value_encoded(&binding, None, encoding) }
                .unwrap()
                .0
                .0,
            SqlType::Json(Some(SqlJson::new("[\"\u{3042}\"]".as_bytes().to_vec())))
        );
    }

    #[test]
    fn json_dae_reassembles_every_utf8_and_utf16_split() {
        let text = "[\"\u{e9}\u{1f600}\"]";
        for (c_type, bytes) in [
            (SQL_C_CHAR, text.as_bytes().to_vec()),
            (
                SQL_C_WCHAR,
                text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            ),
        ] {
            assert_eq!(
                dae_plan(c_type, SQL_SS_JSON, None).unwrap(),
                DaePlan::Stream(StreamedSqlType::Json)
            );
            for split in 0..=bytes.len() {
                let transcoder = DaeTranscode::new(c_type, SQL_SS_JSON, SqlCollation::default());
                let mut carry = Vec::new();
                let mut wire = transcoder.push(&mut carry, &bytes[..split]).bytes;
                wire.extend(transcoder.push(&mut carry, &bytes[split..]).bytes);
                assert!(carry.is_empty(), "split {split}");
                assert_eq!(wire, text.as_bytes());
            }
        }
        let transcoder = DaeTranscode::new(SQL_C_CHAR, SQL_SS_JSON, SqlCollation::default());
        for bytes in [
            &[0xff][..],
            &[0xc0, 0xaf],
            &[0xed, 0xa0, 0xbd, 0xed, 0xb8, 0x80],
            &[0xf0, 0x9f],
        ] {
            for split in 0..=bytes.len() {
                let mut carry = Vec::new();
                let mut wire = transcoder.push(&mut carry, &bytes[..split]).bytes;
                wire.extend(transcoder.push(&mut carry, &bytes[split..]).bytes);
                assert_eq!(wire, bytes);
                assert!(carry.is_empty());
            }
        }
    }

    /// `sql_variant` wraps the inner declaration rather than declaring itself,
    /// and cannot hold a `max` type - server error 529 - so a `ColumnSize` of 0
    /// is read as "unstated" and a `ColumnSize` past the target's ceiling is
    /// clamped, rather than either falling through to `max`.
    ///
    /// Bound `SQL_C_WCHAR`; see `a_narrow_variant_wraps_a_bounded_inner_declaration`
    /// for the `SQL_C_CHAR` counterpart the matrix now also admits (AB#47800).
    #[test]
    fn a_variant_wraps_a_bounded_inner_declaration() {
        let wide =
            |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };

        let cases: &[(usize, u16)] = &[
            (8, 8),
            // Unstated: the wide ceiling, not `max`.
            (0, SQL_PREC_NCHAR as u16),
            // Past the wide ceiling but inside the narrow one: clamped, not `max`.
            (5000, SQL_PREC_NCHAR as u16),
            // `SQL_SS_VARIANT` has no upper bound at bind (`type_rules.rs`
            // answers `true` for it), so the clamp has to hold for any size.
            (8001, SQL_PREC_NCHAR as u16),
            (usize::MAX, SQL_PREC_NCHAR as u16),
        ];

        for &(column_size, expected) in cases {
            let mut bytes = wide("hi");
            let mut ind: SqlLen = 4;
            let mut p = param(SQL_C_WCHAR, bytes.as_mut_ptr() as *mut c_void, &mut ind);
            p.sql_type = SQL_SS_VARIANT;
            p.column_size = column_size;
            let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
            match value {
                SqlType::Variant(inner) => assert!(
                    matches!(*inner, SqlType::NVarchar(Some(_), n) if n == expected),
                    "column_size {column_size}: got {inner:?}"
                ),
                other => panic!("column_size {column_size}: expected Variant, got {other:?}"),
            }
        }
    }

    /// A payload past the wide ceiling cannot be sent as `sql_variant` by
    /// anyone: measured on retail 18.6.2.1, 4000 wide characters execute and
    /// 4001 fail with server error 8013 (`42000`, "invalid instance length"),
    /// because `nvarchar(4000)` is already the variant's 8000-byte payload
    /// limit.
    ///
    /// The clamp declares that ceiling, so the overflow is caught here as
    /// `22001` at bind rather than by the server one call later. Both refuse;
    /// only the diagnostic differs.
    #[test]
    fn a_variant_payload_past_the_wide_ceiling_is_truncation() {
        let text = "x".repeat(SQL_PREC_NCHAR + 1);
        let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut ind: SqlLen = SqlLen::try_from(bytes.len()).unwrap();
        let mut p = param(SQL_C_WCHAR, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_VARIANT;
        p.column_size = 0;

        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::StringTruncation);
        assert_eq!(err.diag().state, *b"22001");
    }

    /// Narrow counterpart to `a_variant_wraps_a_bounded_inner_declaration`:
    /// `SQL_C_CHAR` -> `SQL_SS_VARIANT` is the pairing the conversion matrix
    /// admitted once mssql-tds could serialize a narrow (BigVarChar) inner
    /// value (AB#47800). Same rules as the wide case, narrow ceiling.
    #[test]
    fn a_narrow_variant_wraps_a_bounded_inner_declaration() {
        let cases: &[(usize, u16)] = &[
            (8, 8),
            // Unstated: the narrow ceiling, not `max`.
            (0, SQL_PREC_BIGCHARBINARY as u16),
            // Past the narrow ceiling: clamped, not `max`.
            (SQL_PREC_BIGCHARBINARY + 1, SQL_PREC_BIGCHARBINARY as u16),
            (usize::MAX, SQL_PREC_BIGCHARBINARY as u16),
        ];

        for &(column_size, expected) in cases {
            let mut bytes = b"hi".to_vec();
            let mut ind: SqlLen = 2;
            let mut p = param(SQL_C_CHAR, bytes.as_mut_ptr() as *mut c_void, &mut ind);
            p.sql_type = SQL_SS_VARIANT;
            p.column_size = column_size;
            let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
            match value {
                SqlType::Variant(inner) => assert!(
                    matches!(*inner, SqlType::Varchar(Some(_), n) if n == expected),
                    "column_size {column_size}: got {inner:?}"
                ),
                other => panic!("column_size {column_size}: expected Variant, got {other:?}"),
            }
        }
    }

    /// `SQL_C_BINARY` -> `SQL_SS_VARIANT` wraps `varbinary`, the inner type
    /// msodbcsql's `CTypeToSqlType` (`sqlcprot.h`) names for a binary buffer.
    /// Same clamp as the character cases, counted in bytes rather than
    /// characters.
    #[test]
    fn a_binary_variant_wraps_a_bounded_varbinary_declaration() {
        let cases: &[(usize, u16)] = &[
            (8, 8),
            // Unstated: the byte ceiling, not `max`.
            (0, SQL_PREC_BIGCHARBINARY as u16),
            // Past the ceiling: clamped, not `max`.
            (SQL_PREC_BIGCHARBINARY + 1, SQL_PREC_BIGCHARBINARY as u16),
            (usize::MAX, SQL_PREC_BIGCHARBINARY as u16),
        ];

        for &(column_size, expected) in cases {
            let mut bytes = vec![0xDEu8, 0xAD];
            let mut ind: SqlLen = 2;
            let mut p = param(SQL_C_BINARY, bytes.as_mut_ptr() as *mut c_void, &mut ind);
            p.sql_type = SQL_SS_VARIANT;
            p.column_size = column_size;
            let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
            match value {
                SqlType::Variant(inner) => assert!(
                    matches!(*inner, SqlType::VarBinary(Some(_), n) if n == expected),
                    "column_size {column_size}: got {inner:?}"
                ),
                other => panic!("column_size {column_size}: expected Variant, got {other:?}"),
            }
        }
    }

    /// A binary payload past the variant's 8000-byte limit is refused during
    /// parameter conversion - `SQLExecute`, not `SQLBindParameter`, which only
    /// records the binding - matching the character variants. A zero-only
    /// overflow still trims, since the clamp hands `convert_binary_sql` the
    /// same `CheckTrailingZeros` rule a bounded `varbinary` target gets.
    #[test]
    fn a_binary_variant_payload_past_the_byte_ceiling_is_truncation() {
        let mut bytes = vec![0xFFu8; SQL_PREC_BIGCHARBINARY + 1];
        let mut ind: SqlLen = SqlLen::try_from(bytes.len()).unwrap();
        let mut p = param(SQL_C_BINARY, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_VARIANT;
        p.column_size = 0;

        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::StringTruncation);
        assert_eq!(err.diag().state, *b"22001");

        // The accept side of the same boundary: a payload exactly at the
        // ceiling converts intact. Pins the ceiling itself - shortening it by
        // one byte fails here - which the reject case above cannot show.
        let mut at_limit = vec![0xFFu8; SQL_PREC_BIGCHARBINARY];
        let mut ind: SqlLen = SqlLen::try_from(at_limit.len()).unwrap();
        let mut p = param(SQL_C_BINARY, at_limit.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_VARIANT;
        p.column_size = 0;

        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        let SqlType::Variant(inner) = value else {
            panic!("expected Variant, got {value:?}");
        };
        assert!(
            matches!(*inner, SqlType::VarBinary(Some(ref b), _) if b.len() == SQL_PREC_BIGCHARBINARY),
            "a payload exactly at the ceiling must convert intact, got {inner:?}"
        );

        // Zero-only overflow: padding rather than data, so it is trimmed and
        // sent instead of refused. This is the leg parity deviation 21 cites -
        // the reject case above uses `0xFF` and cannot show it, and
        // `an_all_zero_binary_overflow_is_trimmed_silently` covers the plain
        // `varbinary`/`binary`/`image` targets rather than a variant.
        let mut zero_padded = vec![0xFFu8; SQL_PREC_BIGCHARBINARY];
        zero_padded.push(0x00);
        let mut ind: SqlLen = SqlLen::try_from(zero_padded.len()).unwrap();
        let mut p = param(
            SQL_C_BINARY,
            zero_padded.as_mut_ptr() as *mut c_void,
            &mut ind,
        );
        p.sql_type = SQL_SS_VARIANT;
        p.column_size = 0;

        let (value, _) = unsafe { bound_param_to_value(&p) }
            .expect("an all-zero overflow is padding, so it trims rather than failing");
        let SqlType::Variant(inner) = value else {
            panic!("expected Variant, got {value:?}");
        };
        assert!(
            matches!(*inner, SqlType::VarBinary(Some(ref b), _) if b.len() == SQL_PREC_BIGCHARBINARY),
            "the zero padding is dropped, leaving the payload at the ceiling, got {inner:?}"
        );
    }

    /// Every newly bound row must produce a typed NULL from `ParameterType`
    /// alone, since a defaulted binding of these types is the common case and a
    /// NULL has no buffer to read.
    #[test]
    fn every_new_row_types_its_null_from_the_parameter_type() {
        let cases: &[(SqlSmallInt, SqlULen, SqlSmallInt)] = &[
            (SQL_BIT, 0, 0),
            (SQL_REAL, 0, 0),
            (SQL_FLOAT, 0, 0),
            (SQL_DOUBLE, 0, 0),
            (SQL_DECIMAL, 18, 2),
            (SQL_NUMERIC, 18, 2),
            (SQL_GUID, 0, 0),
            (SQL_TYPE_DATE, 0, 0),
            (SQL_TYPE_TIME, 0, 3),
            (SQL_TYPE_TIMESTAMP, 0, 3),
            (SQL_SS_TIME2, 0, 3),
            (SQL_SS_TIMESTAMPOFFSET, 0, 3),
            (SQL_SS_XML, 0, 0),
            (SQL_SS_VARIANT, 0, 0),
        ];
        for (sql_type, column_size, decimal_digits) in cases {
            let mut ind: SqlLen = SQL_NULL_DATA;
            let mut p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
            p.sql_type = *sql_type;
            p.column_size = *column_size;
            p.decimal_digits = *decimal_digits;
            let (value, _) = unsafe { bound_param_to_value(&p) }
                .unwrap_or_else(|e| panic!("sql_type {sql_type}: {e:?}"));
            assert!(
                !matches!(value, SqlType::VarcharMax(_)),
                "sql_type {sql_type} fell back to varchar(max)"
            );
        }
    }

    /// `tvp_type_name` keeps the schema and type but drops the catalog (SQL
    /// Server forbids a cross-database TVP type), and an unqualified name
    /// leaves the schema unset for the server to resolve.
    #[test]
    fn tvp_type_name_keeps_schema_and_type_but_drops_catalog() {
        use crate::handles::desc::UdtNames;
        let names = UdtNames {
            catalog: "mydb".into(),
            schema: "sales".into(),
            type_name: String::new(),
            tvp_type_name: "OrderList".into(),
            assembly_type_name: String::new(),
        };
        let name = tvp_type_name(Some(&names)).unwrap();
        assert_eq!(name.type_name, "OrderList");
        assert_eq!(name.schema_name.as_deref(), Some("sales"));
        assert_eq!(name.db_name, None);

        let unqualified = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let name = tvp_type_name(Some(&unqualified)).unwrap();
        assert_eq!(name.schema_name, None);
    }

    /// A TVP with no type name cannot be resolved by the server.
    #[test]
    fn tvp_type_name_requires_a_name() {
        assert!(matches!(
            tvp_type_name(None),
            Err(ParamBuildError::MissingTableTypeName)
        ));
    }

    #[test]
    fn tvp_longvarchar_cell_defers_byte_limit_until_collation_encoding() {
        let mut column = param(SQL_C_CHAR, std::ptr::null_mut(), std::ptr::null_mut());
        column.sql_type = SQL_LONGVARCHAR;
        column.column_size = 2;

        let value = SqlType::VarcharMax(Some(SqlString::new(
            "éé".as_bytes().to_vec(),
            EncodingType::Utf8,
        )));
        let SqlType::VarcharMax(Some(value)) = normalize_tvp_cell(&column, value).unwrap() else {
            panic!("expected varchar(max) cell");
        };
        assert_eq!(value.bytes, "éé".as_bytes());
    }

    #[test]
    fn tvp_longvarchar_cell_preserves_trailing_space_until_collation_encoding() {
        let mut column = param(SQL_C_CHAR, std::ptr::null_mut(), std::ptr::null_mut());
        column.sql_type = SQL_LONGVARCHAR;
        column.column_size = 3;

        let value = SqlType::VarcharMax(Some(SqlString::new(
            "€ ".as_bytes().to_vec(),
            EncodingType::Utf8,
        )));
        let SqlType::VarcharMax(Some(value)) = normalize_tvp_cell(&column, value).unwrap() else {
            panic!("expected varchar(max) cell");
        };
        assert_eq!(value.bytes, "€ ".as_bytes());
    }

    /// The TVP octet-length slot carries the row count; `SQL_DEFAULT_PARAM` or a null
    /// pointer means an empty table. Other negative values are rejected.
    #[test]
    fn tvp_row_count_reads_the_octet_length_slot() {
        let mut count: SqlLen = 3;
        let p = param(SQL_C_BINARY, std::ptr::null_mut(), &mut count);
        assert_eq!(unsafe { tvp_row_count(&p, 0) }, Ok(Some(3)));

        let mut default: SqlLen = SQL_DEFAULT_PARAM;
        let p = param(SQL_C_BINARY, std::ptr::null_mut(), &mut default);
        assert_eq!(unsafe { tvp_row_count(&p, 0) }, Ok(None));

        let mut null: SqlLen = SQL_NULL_DATA;
        let p = param(SQL_C_BINARY, std::ptr::null_mut(), &mut null);
        assert_eq!(
            unsafe { tvp_row_count(&p, 0) },
            Err(ParamBuildError::InvalidTvpRowCount)
        );

        let p = param(SQL_C_BINARY, std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(unsafe { tvp_row_count(&p, 0) }, Ok(None));
    }

    /// An empty TVP builds without reading any column, carries no rows, and
    /// still needs its type name.
    #[test]
    fn tvp_row_count_preserves_separate_indicator_and_length_pointers() {
        let mut indicator = 0;
        let mut count = 2;
        let mut binding = param(SQL_C_BINARY, std::ptr::null_mut(), &mut indicator);
        binding.octet_length_ptr = &mut count;
        assert_eq!(unsafe { tvp_row_count(&binding, 0) }, Ok(Some(2)));
        binding.strlen_or_ind_ptr = std::ptr::null_mut();
        assert_eq!(unsafe { tvp_row_count(&binding, 0) }, Ok(Some(2)));
        indicator = SQL_NULL_DATA;
        binding.strlen_or_ind_ptr = &mut indicator;
        assert_eq!(
            unsafe { tvp_row_count(&binding, 0) },
            Err(ParamBuildError::InvalidTvpRowCount)
        );
    }

    #[test]
    fn tvp_build_reads_row_count_after_outer_bind_offset_once() {
        let names = UdtNames {
            tvp_type_name: "Rows".into(),
            ..Default::default()
        };
        let mut row_counts: [SqlLen; 3] = [0, 1, 0];
        let mut parent = param(SQL_C_BINARY, std::ptr::null_mut(), row_counts.as_mut_ptr())
            .with_bind_offset(std::mem::size_of::<SqlLen>() as isize);
        parent.column_size = 1;
        assert_eq!(unsafe { tvp_row_count(&parent, 0) }, Ok(Some(1)));
        assert_eq!(
            unsafe { tvp_row_count(&parent, std::mem::size_of::<SqlLen>() as isize) },
            Ok(Some(0))
        );
        assert!(matches!(
            unsafe {
                build_tvp_param(
                    None,
                    &parent,
                    Some(&names),
                    &[None],
                    0,
                    0,
                    SQL_BIND_BY_COLUMN,
                    ClientEncoding::UTF8,
                )
            },
            Err(ParamBuildError::TvpColumnUnbound(0))
        ));
    }

    #[test]
    fn buffered_tvp_cells_validate_fixed_width_payloads() {
        use crate::api::odbc_types::{SQL_C_GUID, SQL_C_SLONG, SQL_C_TYPE_DATE};
        for (c_type, sql_type) in [
            (SQL_C_SLONG, SQL_INTEGER),
            (SQL_C_GUID, SQL_GUID),
            (SQL_C_TYPE_DATE, SQL_TYPE_DATE),
            (SQL_C_NUMERIC, SQL_DECIMAL),
        ] {
            let mut binding = param(c_type, std::ptr::null_mut(), std::ptr::null_mut());
            binding.sql_type = sql_type;
            binding.column_size = 10;
            let width = crate::conversion::parameter_value_stride(c_type, 0).unwrap();
            for length in [0, width - 1] {
                assert!(matches!(
                    buffered_dae_to_value(
                        &binding,
                        &mut vec![0; length],
                        false,
                        ClientEncoding::UTF8
                    ),
                    Err(ParamBuildError::InvalidBufferLength)
                ));
            }
            assert!(
                buffered_dae_to_value(&binding, &mut Vec::new(), true, ClientEncoding::UTF8)
                    .is_ok()
            );
        }
        let mut binding = param(SQL_C_SLONG, std::ptr::null_mut(), std::ptr::null_mut());
        binding.sql_type = SQL_INTEGER;
        assert_eq!(
            buffered_dae_to_value(
                &binding,
                &mut 42i32.to_ne_bytes().to_vec(),
                false,
                ClientEncoding::UTF8
            )
            .unwrap()
            .0,
            SqlType::Int(Some(42))
        );
    }

    #[test]
    fn build_tvp_param_handles_an_empty_table() {
        use crate::handles::desc::UdtNames;
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let mut default: SqlLen = SQL_DEFAULT_PARAM;
        let tvp = param(SQL_C_BINARY, std::ptr::null_mut(), &mut default);
        assert!(
            unsafe {
                build_tvp_param(
                    None,
                    &tvp,
                    Some(&names),
                    &[],
                    0,
                    0,
                    SQL_BIND_BY_COLUMN,
                    ClientEncoding::UTF8,
                )
            }
            .is_ok()
        );

        let err = unsafe {
            build_tvp_param(
                None,
                &tvp,
                None,
                &[],
                0,
                0,
                SQL_BIND_BY_COLUMN,
                ClientEncoding::UTF8,
            )
        }
        .unwrap_err();
        assert!(matches!(err, ParamBuildError::MissingTableTypeName));
    }

    /// A non-empty TVP assembles one SqlType per row from each column's array
    /// buffer; an unbound column is rejected.
    #[test]
    fn build_tvp_param_assembles_rows_and_rejects_unbound_columns() {
        use crate::handles::desc::UdtNames;
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };

        let mut col_values: [i32; 2] = [10, 20];
        let mut col_indicators: [SqlLen; 2] = [0, 0];
        let column = int_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            col_values.as_mut_ptr() as *mut c_void,
            col_indicators.as_mut_ptr(),
        );
        let columns = vec![Some(column)];

        let mut count: SqlLen = 2;
        let mut tvp = param(SQL_C_BINARY, std::ptr::null_mut(), &mut count);
        tvp.column_size = 2;
        assert!(
            unsafe {
                build_tvp_param(
                    None,
                    &tvp,
                    Some(&names),
                    &columns,
                    0,
                    0,
                    SQL_BIND_BY_COLUMN,
                    ClientEncoding::UTF8,
                )
            }
            .is_ok()
        );

        let unbound = vec![None];
        let err = unsafe {
            build_tvp_param(
                None,
                &tvp,
                Some(&names),
                &unbound,
                0,
                0,
                SQL_BIND_BY_COLUMN,
                ClientEncoding::UTF8,
            )
        }
        .unwrap_err();
        assert!(matches!(err, ParamBuildError::TvpColumnUnbound(0)));
    }

    #[test]
    fn json_tvp_streamed_definition_uses_text_metadata() {
        let names = UdtNames {
            tvp_type_name: "JsonList".into(),
            ..Default::default()
        };
        let mut bytes = [b'[', 0, b'1', 0, b']', 0];
        let mut length = SqlLen::try_from(bytes.len()).unwrap();
        let mut column = param(SQL_C_WCHAR, bytes.as_mut_ptr().cast(), &mut length);
        column.sql_type = SQL_SS_JSON;
        let columns = [Some(column)];
        let (_, definitions) = streamed_tvp_definition(Some(&names), &columns).unwrap();
        assert_eq!(
            definitions,
            vec![TvpColumnDef::new(SqlType::NVarcharMax(None))]
        );
        assert!(!tvp_cell_streams(&column));
    }

    #[test]
    fn tvp_long_columns_normalize_templates_and_nulls_to_max() {
        for (sql_type, c_type) in [
            (SQL_LONGVARCHAR, SQL_C_CHAR),
            (SQL_WLONGVARCHAR, SQL_C_WCHAR),
            (SQL_LONGVARBINARY, SQL_C_BINARY),
        ] {
            let mut column = param(c_type, std::ptr::null_mut(), std::ptr::null_mut());
            column.sql_type = sql_type;
            column.column_size = 10;
            let (null, _) = typed_null(sql_type, 10, 0, None).unwrap();
            let expected = match sql_type {
                SQL_LONGVARCHAR => SqlType::VarcharMax(None),
                SQL_WLONGVARCHAR => SqlType::NVarcharMax(None),
                _ => SqlType::VarBinaryMax(None),
            };
            assert_eq!(normalize_tvp_cell(&column, null).unwrap(), expected);
            assert_eq!(
                tvp_column_def(&column).unwrap(),
                TvpColumnDef::new(expected)
            );
        }
    }

    #[test]
    fn json_tvp_bound_and_buffered_rows_have_nvarchar_max_wire_bytes() {
        use crate::handles::stmt::BufferedTvpCell;
        use mssql_tds::test_client_support::serialized_rpc_parameter_wire_bytes;

        let text = "{\"k\":\"\u{e9}\u{20ac}\"}";
        let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let cp1252 = ClientEncoding::for_code_page(1252).unwrap();
        let names = UdtNames {
            tvp_type_name: "JsonRows".into(),
            ..Default::default()
        };
        for (c_type, encoding, bytes) in [
            (SQL_C_CHAR, ClientEncoding::UTF8, text.as_bytes()),
            (SQL_C_CHAR, cp1252, &b"{\"k\":\"\xe9\x80\"}"[..]),
            (SQL_C_BINARY, cp1252, text.as_bytes()),
            (SQL_C_WCHAR, cp1252, wide.as_slice()),
        ] {
            for column_size in [0, 4, SQL_PREC_UNLIMITED] {
                let mut values = bytes.repeat(2);
                let mut lengths = [SqlLen::try_from(bytes.len()).unwrap(), SQL_NULL_DATA];
                let mut column = param(c_type, values.as_mut_ptr().cast(), lengths.as_mut_ptr());
                column.sql_type = SQL_SS_JSON;
                column.column_size = column_size;
                column.buffer_length = SqlLen::try_from(bytes.len()).unwrap();
                let mut count = 2;
                let mut parent = param(SQL_C_BINARY, std::ptr::null_mut(), &mut count);
                parent.column_size = 2;
                let bound = unsafe {
                    build_tvp_param(
                        None,
                        &parent,
                        Some(&names),
                        &[Some(column)],
                        0,
                        0,
                        SQL_BIND_BY_COLUMN,
                        encoding,
                    )
                }
                .unwrap();
                let expected = RpcParameter::new(
                    None,
                    StatusFlags::NONE,
                    SqlType::Table(
                        tvp_type_name(Some(&names)).unwrap(),
                        Some(TvpTableData::new(
                            vec![TvpColumnDef::new(SqlType::NVarcharMax(None))],
                            vec![
                                vec![SqlType::NVarcharMax(Some(SqlString::new(
                                    wide.clone(),
                                    EncodingType::Utf16,
                                )))],
                                vec![SqlType::NVarcharMax(None)],
                            ],
                        )),
                    ),
                );
                let collation = SqlCollation::default();
                let expected_bytes =
                    serialized_rpc_parameter_wire_bytes(&expected, &collation).unwrap();
                let actual_bytes = serialized_rpc_parameter_wire_bytes(&bound, &collation).unwrap();
                assert!(
                    actual_bytes
                        .windows(3)
                        .any(|bytes| bytes == [0xe7, 0xff, 0xff])
                );
                assert_eq!(actual_bytes, expected_bytes);

                let mut cells = [
                    BufferedTvpCell {
                        tvp_index: 0,
                        row_index: 0,
                        column_index: 0,
                        bytes: bytes.to_vec(),
                        is_null: false,
                        value: None,
                    },
                    BufferedTvpCell {
                        tvp_index: 0,
                        row_index: 1,
                        column_index: 0,
                        bytes: Vec::new(),
                        is_null: true,
                        value: None,
                    },
                ];
                let buffered = build_tvp_param_from_dae(
                    None,
                    Some(&names),
                    &[Some(column)],
                    0,
                    2,
                    &mut cells,
                    encoding,
                )
                .unwrap();
                assert_eq!(
                    serialized_rpc_parameter_wire_bytes(&buffered, &collation).unwrap(),
                    expected_bytes
                );
                assert_eq!(column.sql_type, SQL_SS_JSON);
            }
        }
    }

    #[test]
    fn json_tvp_large_utf16_value_keeps_its_buffer_and_text_wire_format() {
        use mssql_tds::test_client_support::serialized_rpc_parameter_wire_bytes;

        let text = format!(
            "{{\"k\":\"{}\"}}",
            "\u{e9}\u{20ac}\u{1f600}".repeat(200_000)
        );
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let pointer = bytes.as_ptr();
        let string = json_tvp_input_text(AppValue::WideText(bytes), ClientEncoding::UTF8).unwrap();
        assert_eq!(string.bytes.as_ptr(), pointer);
        let mut length = SqlLen::try_from(string.bytes.len()).unwrap();
        assert!(length > 1024 * 1024);
        let mut column = param(
            SQL_C_WCHAR,
            string.bytes.as_ptr().cast_mut().cast(),
            &mut length,
        );
        column.sql_type = SQL_SS_JSON;
        column.column_size = 1;
        column.buffer_length = length;
        let json = unsafe { bound_tvp_cell_to_value(&column, ClientEncoding::UTF8) }.unwrap();
        let mut buffered = string.bytes.clone();
        let buffered_pointer = buffered.as_ptr();
        let (buffered_value, _) =
            buffered_dae_to_value(&column, &mut buffered, false, ClientEncoding::UTF8).unwrap();
        let SqlType::NVarcharMax(Some(buffered_text)) = &buffered_value else {
            panic!("expected a wide DAE table cell");
        };
        assert_eq!(buffered_text.bytes.as_ptr(), buffered_pointer);
        assert!(buffered.is_empty());
        let expected =
            RpcParameter::new(None, StatusFlags::NONE, SqlType::NVarcharMax(Some(string)));
        let actual = RpcParameter::new(None, StatusFlags::NONE, json);
        let buffered = RpcParameter::new(None, StatusFlags::NONE, buffered_value);
        let collation = SqlCollation::default();
        let expected_bytes = serialized_rpc_parameter_wire_bytes(&expected, &collation).unwrap();
        assert!(expected_bytes.len() > usize::try_from(length).unwrap());
        assert_eq!(
            serialized_rpc_parameter_wire_bytes(&actual, &collation).unwrap(),
            expected_bytes
        );
        assert_eq!(
            serialized_rpc_parameter_wire_bytes(&buffered, &collation).unwrap(),
            expected_bytes
        );
    }

    /// AB#52278: narrow json TVP text in a legacy client code page keeps the
    /// character after an undefined byte, bound or at execution.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn json_tvp_narrow_text_keeps_the_character_after_an_invalid_byte() {
        let encoding = ClientEncoding::for_code_page(1253).unwrap();
        let narrow = b"{\"k\":\"\xd2x\"}";
        let expected: Vec<u8> = "{\"k\":\"?x\"}"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();

        let mut length = SqlLen::try_from(narrow.len()).unwrap();
        let mut column = param(SQL_C_CHAR, narrow.as_ptr().cast_mut().cast(), &mut length);
        column.sql_type = SQL_SS_JSON;
        column.buffer_length = length;
        let bound = unsafe { bound_tvp_cell_to_value(&column, encoding) }.unwrap();
        let SqlType::NVarcharMax(Some(bound)) = bound else {
            panic!("expected a json cell sent as nvarchar(max)");
        };
        assert_eq!(bound.bytes, expected);

        let (streamed, _) =
            buffered_dae_to_value(&column, &mut narrow.to_vec(), false, encoding).unwrap();
        let SqlType::NVarcharMax(Some(streamed)) = streamed else {
            panic!("expected a json DAE cell sent as nvarchar(max)");
        };
        assert_eq!(streamed.bytes, expected);
    }

    #[test]
    fn json_tvp_rejects_invalid_binary_but_uses_ordinary_text_conversion() {
        for bytes in [
            &b"\xff"[..],
            &b"\xe2"[..],
            &b"\xed\xa0\x80"[..],
            &b"\xf4\x90\x80\x80"[..],
        ] {
            let mut column = param(
                SQL_C_BINARY,
                bytes.as_ptr().cast_mut().cast(),
                std::ptr::null_mut(),
            );
            column.sql_type = SQL_SS_JSON;
            let mut length = SqlLen::try_from(bytes.len()).unwrap();
            column.strlen_or_ind_ptr = &raw mut length;
            column.octet_length_ptr = &raw mut length;
            assert_eq!(
                unsafe { bound_tvp_cell_to_value(&column, ClientEncoding::UTF8) },
                Err(ParamBuildError::Value(ConvError::InvalidCharacterValue))
            );
            assert_eq!(
                buffered_dae_to_value(&column, &mut bytes.to_vec(), false, ClientEncoding::UTF8),
                Err(ParamBuildError::Value(ConvError::InvalidCharacterValue))
            );
        }
        for bytes in [vec![b'{'], vec![b'{', 0, 0xff], vec![0x3d, 0xd8]] {
            let mut length = SqlLen::try_from(bytes.len()).unwrap();
            let mut column = param(SQL_C_WCHAR, bytes.as_ptr().cast_mut().cast(), &mut length);
            column.sql_type = SQL_SS_JSON;
            let expected = SqlType::NVarcharMax(Some(SqlString::new(
                bytes[..bytes.len() & !1].to_vec(),
                EncodingType::Utf16,
            )));
            assert_eq!(
                unsafe { bound_tvp_cell_to_value(&column, ClientEncoding::UTF8) }.unwrap(),
                expected
            );
            assert_eq!(
                buffered_dae_to_value(&column, &mut bytes.clone(), false, ClientEncoding::UTF8)
                    .unwrap()
                    .0,
                expected
            );
        }
        let mut column = param(SQL_C_CHAR, std::ptr::null_mut(), std::ptr::null_mut());
        column.sql_type = SQL_SS_JSON;
        for bytes in [b"{\"\xe2".as_slice(), b"\xff".as_slice()] {
            let mut length = SqlLen::try_from(bytes.len()).unwrap();
            column.parameter_value_ptr = bytes.as_ptr().cast_mut().cast();
            column.strlen_or_ind_ptr = &raw mut length;
            column.octet_length_ptr = &raw mut length;
            let expected = SqlType::NVarcharMax(Some(SqlString::new(
                String::from_utf8_lossy(bytes)
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
                EncodingType::Utf16,
            )));
            assert_eq!(
                unsafe { bound_tvp_cell_to_value(&column, ClientEncoding::UTF8) }.unwrap(),
                expected
            );
            assert_eq!(
                buffered_dae_to_value(&column, &mut bytes.to_vec(), false, ClientEncoding::UTF8)
                    .unwrap()
                    .0,
                expected
            );
        }
        column.c_type = SQL_C_BINARY;
        assert!(
            buffered_dae_to_value(
                &column,
                &mut b"{\"k\":".to_vec(),
                false,
                ClientEncoding::UTF8
            )
            .is_ok()
        );
    }

    #[test]
    fn json_tvp_cp932_substitutes_incomplete_text_and_preserves_internal_errors() {
        use crate::conversion::client_encoding::test_support::{Call, with_failure};

        let encoding = ClientEncoding::for_code_page(932).unwrap();
        let mut column = param(SQL_C_CHAR, std::ptr::null_mut(), std::ptr::null_mut());
        column.sql_type = SQL_SS_JSON;
        let replacement = "\u{30fb}";
        for (bytes, expected) in [
            (b"\x82".as_slice(), replacement.to_owned()),
            (
                b"{\"k\":\"\x82\xa0\x82".as_slice(),
                format!("{{\"k\":\"\u{3042}{replacement}"),
            ),
        ] {
            let mut length = SqlLen::try_from(bytes.len()).unwrap();
            column.parameter_value_ptr = bytes.as_ptr().cast_mut().cast();
            column.strlen_or_ind_ptr = &raw mut length;
            column.octet_length_ptr = &raw mut length;
            let expected = SqlType::NVarcharMax(Some(SqlString::new(
                expected.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                EncodingType::Utf16,
            )));
            assert_eq!(
                unsafe { bound_tvp_cell_to_value(&column, encoding) }.unwrap(),
                expected
            );
            assert_eq!(
                buffered_dae_to_value(&column, &mut bytes.to_vec(), false, encoding)
                    .unwrap()
                    .0,
                expected
            );
        }

        let mut buffer = b"{\"k\":\"\x82\xa0\"}".to_vec();
        let error = with_failure(Call::Decode, 0, || {
            buffered_dae_to_value(&column, &mut buffer, false, encoding)
        })
        .unwrap_err();
        assert_eq!(error, ParamBuildError::Value(ConvError::Internal));

        let mut buffer = b"{\"k\":\"\x82\xa0\"}".to_vec();
        assert_eq!(
            buffered_dae_to_value(&column, &mut buffer, false, encoding)
                .unwrap()
                .0,
            SqlType::NVarcharMax(Some(SqlString::new(
                "{\"k\":\"\u{3042}\"}"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
                EncodingType::Utf16,
            )))
        );
    }

    #[test]
    fn tvp_numeric_normalization_truncates_and_checks_column_precision() {
        let mut column = param(SQL_C_NUMERIC, std::ptr::null_mut(), std::ptr::null_mut());
        column.sql_type = SQL_NUMERIC;
        column.column_size = 2;
        column.decimal_digits = 0;
        for (mantissa, expected) in [(120, 12), (124, 12), (125, 12), (-125, -12), (995, 99)] {
            let value = SqlType::Numeric(Some(decimal_from_magnitude(mantissa, 3, 1).unwrap()));
            let actual = normalize_tvp_cell(&column, value).unwrap();
            assert_eq!(
                actual,
                SqlType::Numeric(Some(decimal_from_magnitude(expected, 2, 0).unwrap()))
            );
        }
        let overflow = SqlType::Numeric(Some(decimal_from_magnitude(1005, 4, 1).unwrap()));
        assert!(matches!(
            normalize_tvp_cell(&column, overflow),
            Err(ParamBuildError::Value(ConvError::OutOfRange))
        ));
        column.column_size = 5;
        column.decimal_digits = 2;
        let value = SqlType::Numeric(Some(decimal_from_magnitude(12, 2, 0).unwrap()));
        assert_eq!(
            normalize_tvp_cell(&column, value).unwrap(),
            SqlType::Numeric(Some(decimal_from_magnitude(1200, 5, 2).unwrap()))
        );
    }

    #[test]
    fn tvp_numeric_bound_cells_truncate_from_application_scale() {
        use crate::handles::desc::UdtNames;
        use mssql_tds::test_client_support::rpc_parameter_value;

        let mut source = numeric_struct(1235, 1, 1);
        let mut indicator = std::mem::size_of::<SqlNumericStruct>() as SqlLen;
        let mut column = param(SQL_C_NUMERIC, (&raw mut source).cast(), &mut indicator);
        column.sql_type = SQL_DECIMAL;
        column.column_size = 10;
        column.decimal_digits = 2;
        column.app_precision = 10;
        column.app_scale = 3;

        assert_eq!(
            unsafe { bound_param_to_value(&column) }.unwrap().0,
            SqlType::Decimal(Some(DecimalParts::new(true, 10, 2, 123)))
        );

        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let mut row_count: SqlLen = 1;
        let mut tvp = param(SQL_C_BINARY, std::ptr::null_mut(), &mut row_count);
        tvp.column_size = 1;
        let rpc = unsafe {
            build_tvp_param(
                None,
                &tvp,
                Some(&names),
                &[Some(column)],
                0,
                0,
                SQL_BIND_BY_COLUMN,
                ClientEncoding::UTF8,
            )
        }
        .unwrap();
        let SqlType::Table(_, Some(data)) = rpc_parameter_value(&rpc).unwrap() else {
            panic!("expected a materialized TVP");
        };
        assert_eq!(
            data.rows,
            vec![vec![SqlType::Decimal(Some(DecimalParts::new(
                true, 10, 2, 123
            )))]]
        );
        assert_eq!(source.scale, 3);
    }

    #[test]
    fn tvp_numeric_dae_cells_truncate_from_application_scale() {
        use crate::handles::desc::UdtNames;
        use crate::handles::stmt::BufferedTvpCell;
        use mssql_tds::test_client_support::rpc_parameter_value;

        let source = numeric_struct(1235, 1, 1);
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&raw const source).cast::<u8>(),
                std::mem::size_of::<SqlNumericStruct>(),
            )
        }
        .to_vec();
        let mut column = param(SQL_C_NUMERIC, std::ptr::null_mut(), std::ptr::null_mut());
        column.sql_type = SQL_DECIMAL;
        column.column_size = 10;
        column.decimal_digits = 2;
        column.app_precision = 10;
        column.app_scale = 3;
        let mut cells = [BufferedTvpCell {
            tvp_index: 0,
            row_index: 0,
            column_index: 0,
            bytes,
            is_null: false,
            value: None,
        }];
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };

        let rpc = build_tvp_param_from_dae(
            None,
            Some(&names),
            &[Some(column)],
            0,
            1,
            &mut cells,
            ClientEncoding::UTF8,
        )
        .unwrap();
        let SqlType::Table(_, Some(data)) = rpc_parameter_value(&rpc).unwrap() else {
            panic!("expected a materialized TVP");
        };
        assert_eq!(
            data.rows,
            vec![vec![SqlType::Decimal(Some(DecimalParts::new(
                true, 10, 2, 123
            )))]]
        );
    }

    #[test]
    fn tvp_numeric_bound_cells_reject_precision_overflow() {
        use crate::handles::desc::UdtNames;

        let mut source = numeric_struct(10005, 1, 3);
        let mut indicator = std::mem::size_of::<SqlNumericStruct>() as SqlLen;
        let mut column = param(SQL_C_NUMERIC, (&raw mut source).cast(), &mut indicator);
        column.sql_type = SQL_DECIMAL;
        column.column_size = 3;
        column.decimal_digits = 2;
        column.app_precision = 3;
        column.app_scale = 3;

        assert!(matches!(
            unsafe { bound_tvp_cell_to_value(&column, ClientEncoding::UTF8) },
            Err(ParamBuildError::Value(ConvError::OutOfRange))
        ));

        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let mut row_count: SqlLen = 1;
        let mut tvp = param(SQL_C_BINARY, std::ptr::null_mut(), &mut row_count);
        tvp.column_size = 1;
        let result = unsafe {
            build_tvp_param(
                None,
                &tvp,
                Some(&names),
                &[Some(column)],
                0,
                0,
                SQL_BIND_BY_COLUMN,
                ClientEncoding::UTF8,
            )
        };
        assert!(matches!(
            result,
            Err(ParamBuildError::TvpCellConversion {
                row: 0,
                column: 0,
                diagnostic
            }) if diagnostic.state == ERR_NUMERIC_OUT_OF_RANGE.state
        ));
    }

    #[test]
    fn tvp_numeric_dae_cells_reject_precision_overflow() {
        use crate::handles::desc::UdtNames;
        use crate::handles::stmt::BufferedTvpCell;

        let source = numeric_struct(10005, 1, 3);
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&raw const source).cast::<u8>(),
                std::mem::size_of::<SqlNumericStruct>(),
            )
        }
        .to_vec();
        let mut column = param(SQL_C_NUMERIC, std::ptr::null_mut(), std::ptr::null_mut());
        column.sql_type = SQL_DECIMAL;
        column.column_size = 3;
        column.decimal_digits = 2;
        column.app_precision = 3;
        column.app_scale = 3;
        let mut cells = [BufferedTvpCell {
            tvp_index: 0,
            row_index: 0,
            column_index: 0,
            bytes,
            is_null: false,
            value: None,
        }];
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };

        let result = build_tvp_param_from_dae(
            None,
            Some(&names),
            &[Some(column)],
            0,
            1,
            &mut cells,
            ClientEncoding::UTF8,
        );
        assert!(matches!(
            result,
            Err(ParamBuildError::TvpCellConversion {
                row: 0,
                column: 0,
                diagnostic
            }) if diagnostic.state == ERR_NUMERIC_OUT_OF_RANGE.state
        ));
    }

    #[test]
    fn empty_dae_tvp_has_the_same_default_status_as_a_bound_empty_table() {
        let names = crate::handles::desc::UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let mut count: SqlLen = 0;
        let tvp = param(SQL_C_BINARY, std::ptr::null_mut(), &mut count);
        let bound = unsafe {
            build_tvp_param(
                None,
                &tvp,
                Some(&names),
                &[],
                0,
                0,
                SQL_BIND_BY_COLUMN,
                ClientEncoding::UTF8,
            )
        }
        .unwrap();
        let dae =
            build_tvp_param_from_dae(None, Some(&names), &[], 0, 0, &mut [], ClientEncoding::UTF8)
                .unwrap();
        use mssql_tds::test_client_support::{rpc_parameter_status, rpc_parameter_value};
        assert_eq!(
            rpc_parameter_status(&dae).bits(),
            StatusFlags::DEFAULT_VALUE.bits()
        );
        assert_eq!(
            rpc_parameter_status(&bound).bits(),
            rpc_parameter_status(&dae).bits()
        );
        assert_eq!(
            rpc_parameter_value(&bound).unwrap(),
            rpc_parameter_value(&dae).unwrap()
        );
    }

    #[test]
    fn build_tvp_param_from_dae_assembles_buffered_cells() {
        use crate::handles::desc::UdtNames;
        use crate::handles::stmt::BufferedTvpCell;
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let column = int_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        let mut cells = [BufferedTvpCell {
            tvp_index: 0,
            row_index: 0,
            column_index: 0,
            bytes: 42_i32.to_ne_bytes().to_vec(),
            is_null: false,
            value: None,
        }];

        let rpc = build_tvp_param_from_dae(
            None,
            Some(&names),
            &[Some(column)],
            0,
            1,
            &mut cells,
            ClientEncoding::UTF8,
        )
        .unwrap();
        match mssql_tds::test_client_support::rpc_parameter_value(&rpc).unwrap() {
            SqlType::Table(_, Some(data)) => {
                assert_eq!(data.rows, vec![vec![SqlType::Int(Some(42))]]);
            }
            other => panic!("expected a materialized TVP, got {other:?}"),
        }
    }

    #[test]
    fn tvp_row_count_cannot_exceed_bound_capacity() {
        use crate::handles::desc::UdtNames;
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let mut count: SqlLen = 2;
        let mut tvp = param(SQL_C_BINARY, std::ptr::null_mut(), &mut count);
        tvp.column_size = 1;
        assert!(matches!(
            unsafe {
                build_tvp_param(
                    None,
                    &tvp,
                    Some(&names),
                    &[],
                    0,
                    0,
                    SQL_BIND_BY_COLUMN,
                    ClientEncoding::UTF8,
                )
            },
            Err(ParamBuildError::InvalidTvpRowCount)
        ));
    }

    #[test]
    fn materialized_tvp_builder_requires_dae_cells_to_be_staged() {
        use crate::handles::desc::UdtNames;
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let mut count: SqlLen = 1;
        let mut tvp = param(SQL_C_BINARY, std::ptr::null_mut(), &mut count);
        tvp.column_size = 1;

        let mut value = 42_i32;
        let mut indicator = SQL_DATA_AT_EXEC;
        let column = int_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            (&mut value as *mut i32).cast(),
            &mut indicator,
        );
        assert!(matches!(
            unsafe {
                build_tvp_param(
                    None,
                    &tvp,
                    Some(&names),
                    &[Some(column)],
                    0,
                    0,
                    SQL_BIND_BY_COLUMN,
                    ClientEncoding::UTF8,
                )
            },
            Err(ParamBuildError::TvpColumnDataAtExec(0))
        ));
    }

    #[test]
    fn tvp_row_reservation_fails_without_aborting_for_extreme_counts() {
        use crate::handles::desc::UdtNames;
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };
        let mut count = SqlLen::MAX;
        let mut tvp = param(SQL_C_BINARY, std::ptr::null_mut(), &mut count);
        tvp.column_size = SqlULen::MAX;
        assert!(matches!(
            unsafe {
                build_tvp_param(
                    None,
                    &tvp,
                    Some(&names),
                    &[],
                    0,
                    0,
                    SQL_BIND_BY_COLUMN,
                    ClientEncoding::UTF8,
                )
            },
            Err(ParamBuildError::MemoryAllocation)
        ));
    }

    #[test]
    fn tvp_bind_offset_applies_to_top_level_and_column_indicators_and_values() {
        use crate::handles::desc::UdtNames;
        let names = UdtNames {
            tvp_type_name: "OrderList".into(),
            ..Default::default()
        };

        let mut row_count_buffer = [0u8; 16];
        unsafe {
            row_count_buffer
                .as_mut_ptr()
                .add(4)
                .cast::<SqlLen>()
                .write_unaligned(1);
        }
        let mut tvp = param(
            SQL_C_BINARY,
            std::ptr::null_mut(),
            row_count_buffer.as_mut_ptr().cast(),
        );
        tvp.column_size = 1;

        let mut values = [10i32, 42];
        let mut indicator_buffer = [0u8; 16];
        unsafe {
            indicator_buffer
                .as_mut_ptr()
                .add(4)
                .cast::<SqlLen>()
                .write_unaligned(0);
        }
        let mut column = int_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            values.as_mut_ptr().cast(),
            indicator_buffer.as_mut_ptr().cast(),
        );
        column.buffer_length = size_of::<i32>() as SqlLen;

        let rpc = unsafe {
            build_tvp_param(
                None,
                &tvp,
                Some(&names),
                &[Some(column)],
                4,
                4,
                SQL_BIND_BY_COLUMN,
                ClientEncoding::UTF8,
            )
        }
        .unwrap();
        match mssql_tds::test_client_support::rpc_parameter_value(&rpc).unwrap() {
            SqlType::Table(_, Some(data)) => {
                assert_eq!(data.rows, vec![vec![SqlType::Int(Some(42))]]);
            }
            other => panic!("expected a materialized TVP, got {other:?}"),
        }
    }

    /// One buffer, four declarations: the wire type follows `ParameterType`, so
    /// the server sees the type the application asked for rather than the width
    /// of the C buffer it happened to bind.
    #[test]
    fn parameter_type_names_the_wire_type_not_the_c_type() {
        let cases: &[(SqlSmallInt, SqlType)] = &[
            (SQL_TINYINT, SqlType::TinyInt(Some(7))),
            (SQL_SMALLINT, SqlType::SmallInt(Some(7))),
            (SQL_INTEGER, SqlType::Int(Some(7))),
            (SQL_BIGINT, SqlType::BigInt(Some(7))),
        ];
        for (sql_type, expected) in cases {
            let mut v: i32 = 7;
            let mut ind: SqlLen = 4;
            let p = int_param(
                SQL_C_SLONG,
                *sql_type,
                &mut v as *mut i32 as *mut c_void,
                &mut ind,
            );
            let (value, metadata) = unsafe { bound_param_to_value(&p) }.unwrap();
            assert_eq!(&value, expected, "case: sql_type {sql_type}");
            assert_eq!(metadata, None, "case: sql_type {sql_type}");
        }
    }

    /// A value the target cannot hold is 22003, not a silently wrapped value.
    #[test]
    fn value_outside_the_target_range_is_22003() {
        let mut v: i32 = 300;
        let mut ind: SqlLen = 4;
        let p = int_param(
            SQL_C_SLONG,
            SQL_TINYINT,
            &mut v as *mut i32 as *mut c_void,
            &mut ind,
        );
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::Value(ConvError::OutOfRange));
        assert_eq!(err.diag().state, *b"22003");
    }

    /// `SQL_C_UBIGINT` is the one C type whose range exceeds every SQL target.
    #[test]
    fn ubigint_above_i64_max_is_22003() {
        let mut v: u64 = i64::MAX as u64 + 1;
        let mut ind: SqlLen = 8;
        let p = int_param(
            SQL_C_UBIGINT,
            SQL_BIGINT,
            &mut v as *mut u64 as *mut c_void,
            &mut ind,
        );
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::Value(ConvError::OutOfRange));
    }

    #[test]
    fn integer_null_is_typed_by_parameter_type() {
        for c_type in [SQL_C_SLONG, SQL_C_UBIGINT, SQL_C_STINYINT] {
            let mut ind: SqlLen = SQL_NULL_DATA;
            let mut p = int_param(c_type, SQL_INTEGER, std::ptr::null_mut(), &mut ind);
            p.column_size = 10;
            let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
            assert!(matches!(value, SqlType::Int(None)), "c_type {c_type}");
        }
    }

    /// Every SQL type bind time calls `Supported` must have a NULL spelling, so
    /// a parameter that binds can never fail at execute with "SQL type not
    /// implemented". `SQL_SS_UDT` / `SQL_SS_TABLE` are the documented exception:
    /// they need a server type name no describe call reports, and are rejected
    /// at bind instead. Metadata validity is a separate concern, so only the
    /// missing-arm error is checked.
    #[test]
    fn every_supported_sql_type_has_a_typed_null() {
        use crate::api::odbc_types::SQL_SS_TABLE;
        use crate::api::type_rules::{SqlTypeSupport, classify_parameter_sql_type};

        let mut checked = 0;
        for sql_type in -160..=120 {
            if classify_parameter_sql_type(sql_type) != SqlTypeSupport::Supported
                || matches!(sql_type, SQL_SS_UDT | SQL_SS_TABLE)
            {
                continue;
            }
            checked += 1;
            assert!(
                !matches!(
                    typed_null(sql_type, 10, 0, None),
                    Err(ParamBuildError::UnsupportedSqlType(_))
                ),
                "no typed NULL for supported SQL type {sql_type}"
            );
        }
        assert!(checked > 0, "no supported SQL types found");
    }

    /// The matrix promises at bind time that execute can convert the pairing, so
    /// no pairing it accepts may come back "not implemented" from here.
    #[test]
    fn every_accepted_pairing_is_convertible() {
        let mut buf = [0u8; 32];
        let mut checked = 0;
        for c_type in -160..=120 {
            // Resolved at bind, so it never reaches the matrix.
            if c_type == SQL_C_DEFAULT {
                continue;
            }
            for sql_type in -160..=120 {
                if !is_supported_conversion(c_type, sql_type) {
                    continue;
                }
                let mut ind: SqlLen = 0;
                let mut p = param(c_type, buf.as_mut_ptr() as *mut c_void, &mut ind);
                p.sql_type = sql_type;
                p.column_size = 10;
                if let Err(
                    e @ (ParamBuildError::UnsupportedCType(_)
                    | ParamBuildError::UnsupportedSqlType(_)
                    | ParamBuildError::ConversionNotImplemented),
                ) = unsafe { bound_param_to_value(&p) }
                {
                    panic!(
                        "matrix accepts {c_type} -> {sql_type} but the converter returned {e:?}"
                    );
                }
                checked += 1;
            }
        }
        assert!(checked > 0, "matrix iteration found no supported pairings");
    }

    #[test]
    fn char_nts_becomes_varchar() {
        let mut buf: Vec<u8> = b"hello\0".to_vec();
        let mut ind: SqlLen = SQL_NTS as SqlLen;
        let mut p = param(SQL_C_CHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_VARCHAR;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::VarcharMax(Some(s)) => assert_eq!(s.to_utf8_string(), "hello"),
            other => panic!("expected VarcharMax(Some), got {other:?}"),
        }
    }

    /// Non-ASCII must survive the narrow path through `SqlString`'s UTF-8 tag,
    /// which AB#47576 relies on when it drops the UTF-16 transcode.
    #[test]
    fn char_round_trips_non_ascii_utf8() {
        let mut buf: Vec<u8> = "caf\u{e9} \u{2615}\0".as_bytes().to_vec();
        let mut ind: SqlLen = SQL_NTS as SqlLen;
        let mut p = param(SQL_C_CHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_VARCHAR;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::VarcharMax(Some(s)) => {
                assert_eq!(s.to_utf8_string(), "caf\u{e9} \u{2615}")
            }
            other => panic!("expected VarcharMax(Some), got {other:?}"),
        }
    }

    #[test]
    fn binary_with_indicator_length_becomes_varbinary() {
        let mut buf: Vec<u8> = vec![0x01, 0x00, 0xFF, 0x7E];
        let mut ind: SqlLen = 4;
        let p = binary_param(buf.as_mut_ptr() as *mut c_void, &mut ind);
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::VarBinaryMax(Some(b)) => assert_eq!(b, vec![0x01, 0x00, 0xFF, 0x7E]),
            other => panic!("expected VarBinaryMax(Some), got {other:?}"),
        }
    }

    /// Without an indicator pointer a binary buffer has no stated length, so
    /// the binding's `BufferLength` supplies it.
    #[test]
    fn binary_without_indicator_uses_buffer_length() {
        let mut buf: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let mut p = binary_param(buf.as_mut_ptr() as *mut c_void, std::ptr::null_mut());
        p.buffer_length = 2;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::VarBinaryMax(Some(b)) => assert_eq!(b, vec![0xDE, 0xAD]),
            other => panic!("expected VarBinaryMax(Some), got {other:?}"),
        }
    }

    #[test]
    fn binary_null_indicator_becomes_typed_null() {
        let mut ind: SqlLen = SQL_NULL_DATA;
        let p = binary_param(std::ptr::null_mut(), &mut ind);
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        assert!(matches!(value, SqlType::VarBinaryMax(None)));
    }

    /// A zero-length binary value is empty, not NULL — `SQL_NULL_DATA` is the
    /// only way to bind a NULL.
    #[test]
    fn binary_zero_length_becomes_empty_varbinary() {
        let mut buf: Vec<u8> = vec![0xDE, 0xAD];
        let mut ind: SqlLen = 0;
        let p = binary_param(buf.as_mut_ptr() as *mut c_void, &mut ind);
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::VarBinaryMax(Some(b)) => assert!(b.is_empty()),
            other => panic!("expected VarBinaryMax(Some), got {other:?}"),
        }
    }

    /// `SQL_NTS` on a binary parameter falls back to `BufferLength`, which has
    /// no NUL to stop at and so must be a real length.
    #[test]
    fn binary_nts_with_negative_buffer_length_is_rejected() {
        let mut buf: Vec<u8> = vec![0x01, 0x02];
        let mut ind: SqlLen = SQL_NTS as SqlLen;
        let mut p = binary_param(buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.buffer_length = -1;
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert!(matches!(err, ParamBuildError::InvalidLength(-1)));
        assert_eq!(err.diag().state, ERR_INVALID_STRING_OR_BUFFER_LENGTH.state);
    }

    /// The three C types a value can be supplied in, and the rejection every
    /// other binding gets. `SQLBindParameter` accepts data-at-execution for any
    /// C type, so the refusal lands at execute time.
    #[test]
    fn dae_plan_covers_the_supported_c_types() {
        assert_eq!(
            dae_plan(SQL_C_CHAR, SQL_VARCHAR, None),
            Ok(DaePlan::Stream(StreamedSqlType::VarcharMax))
        );
        assert_eq!(
            dae_plan(SQL_C_WCHAR, SQL_WVARCHAR, None),
            Ok(DaePlan::Stream(StreamedSqlType::NVarcharMax))
        );
        assert_eq!(
            dae_plan(SQL_C_BINARY, SQL_VARBINARY, None),
            Ok(DaePlan::Stream(StreamedSqlType::VarBinaryMax))
        );

        let err = dae_plan(SQL_C_LONG, SQL_VARCHAR, None).unwrap_err();
        assert!(matches!(err, ParamBuildError::UnsupportedCType(SQL_C_LONG)));
        assert_eq!(err.diag().state, ERR_PARAM_C_TYPE_NOT_IMPLEMENTED.state);
    }

    /// The streamed set is the PLP-framable one, and it does not depend on
    /// `ColumnSize`: a bounded `varchar(10)` still streams its body and carries
    /// its length in the declaration instead. This is msodbcsql's
    /// `IsPartialLenType` (`odbc/sqlcprot.h:1421`) driving the same branch in
    /// `PutParamData` (AB#47590).
    #[test]
    fn dae_plan_streams_every_partial_length_type() {
        for (c_type, sql_type) in [
            (SQL_C_CHAR, SQL_VARCHAR),
            (SQL_C_CHAR, SQL_LONGVARCHAR),
            (SQL_C_WCHAR, SQL_WVARCHAR),
            (SQL_C_WCHAR, SQL_WLONGVARCHAR),
            (SQL_C_BINARY, SQL_VARBINARY),
            (SQL_C_BINARY, SQL_LONGVARBINARY),
            (SQL_C_WCHAR, SQL_SS_XML),
        ] {
            assert!(
                matches!(dae_plan(c_type, sql_type, None), Ok(DaePlan::Stream(_))),
                "{c_type}/{sql_type} is PLP-framable and should stream"
            );
        }
    }

    /// Everything that cannot be PLP-framed is collected and converted whole,
    /// the branch msodbcsql serves with `WriteToExtBuffer`
    /// (`odbc/sqlccmd.cpp:4913`).
    #[test]
    fn dae_plan_buffers_what_cannot_be_plp_framed() {
        for (c_type, sql_type) in [
            (SQL_C_CHAR, SQL_CHAR),
            (SQL_C_WCHAR, SQL_WCHAR),
            (SQL_C_BINARY, SQL_BINARY),
            (SQL_C_BINARY, SQL_SS_XML),
            (SQL_C_CHAR, SQL_SS_UDT),
            (SQL_C_WCHAR, SQL_SS_UDT),
            (SQL_C_CHAR, SQL_INTEGER),
            (SQL_C_WCHAR, SQL_BIGINT),
        ] {
            assert_eq!(
                dae_plan(c_type, sql_type, None),
                Ok(DaePlan::Buffer),
                "{c_type}/{sql_type} cannot be PLP-framed"
            );
        }
    }

    /// A bounded declaration narrows the `@params` entry while the value body
    /// stays PLP; `ColumnSize` 0 is the `max` spelling and needs none.
    #[test]
    fn dae_streamed_declaration_narrows_only_a_bounded_parameter() {
        assert_eq!(dae_streamed_declaration(SQL_VARCHAR, 0, false), Ok(None));
        assert_eq!(
            dae_streamed_declaration(SQL_VARCHAR, 10, false),
            Ok(Some(SqlType::Varchar(None, 10)))
        );
        assert_eq!(
            dae_streamed_declaration(SQL_WVARCHAR, 10, false),
            Ok(Some(SqlType::NVarchar(None, 10)))
        );
        assert_eq!(
            dae_streamed_declaration(SQL_VARBINARY, 10, false),
            Ok(Some(SqlType::VarBinary(None, 10)))
        );
        for (sql_type, legacy) in [
            (SQL_LONGVARCHAR, SqlType::Text(None)),
            (SQL_WLONGVARCHAR, SqlType::NText(None)),
            (SQL_LONGVARBINARY, SqlType::Image(None)),
        ] {
            assert_eq!(
                dae_streamed_declaration(sql_type, 10, false),
                Ok(Some(legacy))
            );
            assert_eq!(dae_streamed_declaration(sql_type, 10, true), Ok(None));
        }
    }

    #[test]
    fn long_as_max_controls_values_nulls_and_buffered_dae_without_changing_bounds() {
        use mssql_tds::test_client_support::rpc_parameter_declaration;

        for (sql_type, c_type, legacy, max, wire) in [
            (
                SQL_LONGVARCHAR,
                SQL_C_CHAR,
                "text",
                "varchar(max)",
                "VarcharMax",
            ),
            (
                SQL_WLONGVARCHAR,
                SQL_C_CHAR,
                "ntext",
                "nvarchar(max)",
                "NVarcharMax",
            ),
            (
                SQL_LONGVARBINARY,
                SQL_C_BINARY,
                "image",
                "varbinary(max)",
                "VarBinaryMax",
            ),
        ] {
            for long_as_max in [false, true] {
                let expected = if long_as_max { max } else { legacy };
                for length in [3, 0, SQL_NULL_DATA] {
                    let mut bytes = *b"abc";
                    let mut indicator = length;
                    let mut binding = param(c_type, bytes.as_mut_ptr().cast(), &mut indicator);
                    binding.sql_type = sql_type;
                    binding.column_size = 3;
                    let (rpc, _) = unsafe {
                        bound_param_to_rpc(Some("@P1".into()), &binding, None, long_as_max)
                    }
                    .unwrap();
                    assert_eq!(rpc_parameter_declaration(&rpc).unwrap(), expected);
                    let data = if length == 0 {
                        b"".as_slice()
                    } else {
                        b"abc".as_slice()
                    };
                    let (buffered, _) = buffered_dae_to_rpc(
                        "@P1".into(),
                        &binding,
                        None,
                        data,
                        length == SQL_NULL_DATA,
                        long_as_max,
                    )
                    .unwrap();
                    assert_eq!(rpc_parameter_declaration(&buffered).unwrap(), expected);
                    let framing = format!("{buffered:?}");
                    assert!(
                        framing.contains(&format!("Materialized({wire}(")),
                        "buffered DAE must keep PLP framing: {framing}"
                    );
                }
                let mut bytes = *b"abcd";
                let mut indicator = 4;
                let mut binding = param(c_type, bytes.as_mut_ptr().cast(), &mut indicator);
                binding.sql_type = sql_type;
                binding.column_size = 3;
                assert!(matches!(
                    unsafe { bound_param_to_rpc(None, &binding, None, long_as_max) },
                    Err(ParamBuildError::StringTruncation)
                ));
                assert!(matches!(
                    buffered_dae_to_rpc("@P1".into(), &binding, None, b"abcd", false, long_as_max),
                    Err(ParamBuildError::StringTruncation)
                ));
            }
        }
    }

    /// A UTF-8 sequence split across two chunks is reassembled rather than
    /// decoding to replacement characters: chunk boundaries are chosen by the
    /// application and have nothing to do with character boundaries.
    #[test]
    fn transcode_carries_a_split_utf8_sequence_into_the_next_chunk() {
        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_WVARCHAR, SqlCollation::default());
        let mut carry = Vec::new();
        // "caf" + the first byte of U+00E9.
        let first = transcode.push(&mut carry, &[b'c', b'a', b'f', 0xC3]).bytes;
        assert_eq!(
            first,
            b"c\0a\0f\0".to_vec(),
            "the partial byte is held back"
        );
        let second = transcode.push(&mut carry, &[0xA9]).bytes;
        assert_eq!(second, vec![0xE9, 0x00], "the completed sequence follows");
        assert!(transcode.finish(&carry).bytes.is_empty());
    }

    /// Drives a whole streamed value through `transcode`, chunk by chunk, and
    /// returns its wire bytes plus whether any chunk substituted a character.
    fn run_transcode(transcode: &DaeTranscode, chunks: &[&[u8]]) -> (Vec<u8>, bool) {
        let mut carry = Vec::new();
        let mut out = Vec::new();
        let mut had_loss = false;
        for chunk in chunks {
            let pushed = transcode.push(&mut carry, chunk);
            had_loss |= pushed.had_loss;
            out.extend(pushed.bytes);
        }
        let tail = transcode.finish(&carry);
        had_loss |= tail.had_loss;
        out.extend(tail.bytes);
        (out, had_loss)
    }

    /// Every UTF-8 sequence width can straddle a boundary, including a 4-byte
    /// one that becomes a surrogate pair.
    #[test]
    fn transcode_carries_every_utf8_sequence_width() {
        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_WVARCHAR, SqlCollation::default());
        for split in 1..4 {
            // U+1F600, four bytes, one surrogate pair.
            let full = "\u{1F600}".as_bytes();
            let (out, _) = run_transcode(&transcode, &[&full[..split], &full[split..]]);
            assert_eq!(
                out,
                vec![0x3D, 0xD8, 0x00, 0xDE],
                "split after {split} byte(s)"
            );
        }
    }

    #[test]
    fn transcode_does_not_carry_invalid_utf8_prefixes() {
        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_WVARCHAR, SqlCollation::default());
        for prefix in [[0xF0, 0x80], [0xED, 0xA0]] {
            let mut carry = Vec::new();
            let output = transcode.push(&mut carry, &prefix).bytes;
            assert!(carry.is_empty(), "invalid prefix must not be carried");
            assert_eq!(output, vec![0xFD, 0xFF, 0xFD, 0xFF]);
        }
    }

    /// A wide buffer feeding a narrow target has its own boundaries: half a
    /// code unit, and a surrogate pair split down the middle.
    ///
    /// Asserted as boundary-independence rather than against fixed bytes: what
    /// the collation makes of an unmappable character is the encoder's business
    /// (and matches the materialized path), but *where the chunks were split*
    /// must not change the answer.
    #[test]
    fn transcode_carries_a_split_utf16_unit() {
        let transcode = DaeTranscode::new(SQL_C_WCHAR, SQL_VARCHAR, SqlCollation::default());
        let mut carry = Vec::new();
        // U+00E9 as UTF-16LE, split between its two bytes.
        assert!(transcode.push(&mut carry, &[0xE9]).bytes.is_empty());
        assert_eq!(transcode.push(&mut carry, &[0x00]).bytes, vec![0xE9]);
        assert!(transcode.finish(&carry).bytes.is_empty());

        // A surrogate pair, whole and then split at every offset. U+1F600 has
        // no representation in this collation's code page, so every split must
        // produce the same substitution *and* the same loss verdict
        // (AB#47598) rather than one of them slipping through unreported.
        // Two bytes, not one: the substitute is per UTF-16 code unit, matching
        // `WideCharToMultiByte` and the engine.
        let pair = [0x3D, 0xD8, 0x00, 0xDE];
        let whole = run_transcode(&transcode, &[&pair]);
        assert_eq!(whole, (b"??".to_vec(), true));
        for split in 1..pair.len() {
            let out = run_transcode(&transcode, &[&pair[..split], &pair[split..]]);
            assert_eq!(out, whole, "split after {split} byte(s) changed the value");
        }
    }

    /// A value that ends part-way through a character has no continuation
    /// coming, so the held bytes are flushed lossily rather than dropped.
    #[test]
    fn transcode_flushes_a_truncated_tail_as_a_replacement() {
        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_WVARCHAR, SqlCollation::default());
        let mut carry = Vec::new();
        assert!(transcode.push(&mut carry, &[0xC3]).bytes.is_empty());
        assert_eq!(transcode.finish(&carry).bytes, vec![0xFD, 0xFF], "U+FFFD");
    }

    /// The same truncated tail against a *narrow* target is the one
    /// substitution site nothing else reaches: every other narrow test feeds
    /// whole characters through `push`, leaving the carry empty by the time
    /// `finish` runs, and the sibling test above targets `SQL_WVARCHAR`, where
    /// U+FFFD is representable and `finish` reports no loss.
    ///
    /// Pins `finish`'s verdict only. It does *not* pin `SQLParamData`'s
    /// `note_code_page_conversion_loss` call on the tail — deleting that line
    /// leaves this green, since this drives the helper directly. The
    /// entry-point half is `DataAtExecutionTruncatedTailWarnsWhenAsked` in the
    /// e2e suite (AB#47598).
    #[test]
    fn transcode_reports_loss_when_flushing_a_truncated_tail_to_a_narrow_target() {
        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_VARCHAR, windows_1252_collation());
        let mut carry = Vec::new();
        assert!(transcode.push(&mut carry, &[0xC3]).bytes.is_empty());
        let tail = transcode.finish(&carry);
        assert_eq!(tail.bytes, b"?", "U+FFFD has no CP1252 representation");
        assert!(tail.had_loss);
    }

    /// A streamed chunk carrying a character the target collation cannot
    /// represent is substituted with `?` -- not the numeric character reference
    /// `encoding_rs` would emit -- and reports the loss, which the caller hands
    /// to the connection for the statement to report (AB#47598).
    #[test]
    fn transcode_substitutes_a_chunk_the_narrow_target_cannot_represent() {
        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_VARCHAR, windows_1252_collation());
        assert_eq!(
            run_transcode(&transcode, &["caf\u{65e5}".as_bytes()]),
            (b"caf?".to_vec(), true)
        );
    }

    /// A chunk that encodes cleanly reports no loss, or every streamed
    /// statement would warn once the attribute is on.
    #[test]
    fn transcode_reports_no_loss_for_a_representable_chunk() {
        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_VARCHAR, windows_1252_collation());
        assert_eq!(
            run_transcode(&transcode, &["caf\u{e9}".as_bytes()]),
            (b"caf\xe9".to_vec(), false)
        );
    }

    /// A pairing whose buffer bytes are already the wire's bytes copies rather
    /// than decoding, so the large-value path keeps its cost.
    #[test]
    fn transcode_passes_matching_encodings_through() {
        let collation = SqlCollation::default();
        assert!(DaeTranscode::new(SQL_C_BINARY, SQL_VARBINARY, collation).is_passthrough());
        assert!(DaeTranscode::new(SQL_C_BINARY, SQL_SS_UDT, collation).is_passthrough());
        assert!(DaeTranscode::new(SQL_C_WCHAR, SQL_WVARCHAR, collation).is_passthrough());
        assert!(DaeTranscode::new(SQL_C_WCHAR, SQL_SS_XML, collation).is_passthrough());
        // A narrow buffer into a wide target always re-encodes.
        assert!(!DaeTranscode::new(SQL_C_CHAR, SQL_WVARCHAR, collation).is_passthrough());
        assert!(!DaeTranscode::new(SQL_C_CHAR, SQL_SS_XML, collation).is_passthrough());
    }

    /// `ColumnSize` bounds a streamed parameter as the chunks arrive, rather
    /// than being left to the declaration: the value body is PLP-framed and so
    /// carries no length of its own, and the bound has to be reported by the
    /// `SQLPutData` that breaches it (AB#47590).
    ///
    /// The unit is the declaration's, so the byte budget scales with the C
    /// buffer's element width - a `SQL_C_WCHAR` character is two bytes where a
    /// binary or narrow one is a single byte.
    #[test]
    fn dae_length_limit_scales_column_size_by_the_buffer_unit() {
        let limit = dae_length_limit(SQL_C_BINARY, SQL_VARBINARY, 2)
            .unwrap()
            .expect("a bounded varbinary is limited");
        assert_eq!(limit.bound, DaeBound::Bytes(2));
        assert_eq!(limit.pad_unit, [0u8]);

        // A narrow target is measured after transcoding into wire bytes.
        let limit = dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 4)
            .unwrap()
            .expect("a bounded varchar is limited");
        assert_eq!(limit.bound, DaeBound::EncodedBytes(4));
        assert_eq!(limit.pad_unit, *b" ");

        // Four characters of nvarchar are eight bytes of SQL_C_WCHAR buffer.
        let limit = dae_length_limit(SQL_C_WCHAR, SQL_WVARCHAR, 4)
            .unwrap()
            .expect("a bounded nvarchar is limited");
        assert_eq!(limit.bound, DaeBound::Bytes(8));
        assert_eq!(limit.pad_unit, [b' ', 0]);
    }

    /// A `max` declaration has no length to enforce. `SQLDescribeParam` reports
    /// `ColumnSize` 0 for one, and a size past the non-`max` ceiling widens to
    /// `max` rather than erroring - the same reading [`variable_length`] gives
    /// the materialized path.
    #[test]
    fn dae_length_limit_is_absent_for_the_max_declarations() {
        for (c_type, sql_type, column_size) in [
            (SQL_C_BINARY, SQL_VARBINARY, 0),
            (SQL_C_CHAR, SQL_VARCHAR, 0),
            (SQL_C_WCHAR, SQL_WVARCHAR, 0),
            (SQL_C_BINARY, SQL_VARBINARY, SQL_PREC_BIGCHARBINARY + 1),
            (SQL_C_CHAR, SQL_VARCHAR, SQL_PREC_BIGCHARBINARY + 1),
            (SQL_C_WCHAR, SQL_WVARCHAR, SQL_PREC_NCHAR + 1),
        ] {
            assert_eq!(
                dae_length_limit(c_type, sql_type, column_size).unwrap(),
                None,
                "{c_type} -> {sql_type} at {column_size} should be unbounded"
            );
        }
    }

    /// `text`/`ntext`/`image` carry no declared length but are still bounded by
    /// `ColumnSize`, exactly as they are when the value is materialized.
    #[test]
    fn dae_length_limit_bounds_the_long_types_by_column_size() {
        let limit = dae_length_limit(SQL_C_BINARY, SQL_LONGVARBINARY, 3)
            .unwrap()
            .expect("image is bounded by ColumnSize");
        assert_eq!(limit.bound, DaeBound::Bytes(3));

        let limit = dae_length_limit(SQL_C_CHAR, SQL_LONGVARCHAR, 3)
            .unwrap()
            .expect("text is bounded by ColumnSize");
        assert_eq!(limit.bound, DaeBound::EncodedBytes(3));
    }

    /// A zero `ColumnSize` is the `max` spelling for the variable-width types
    /// but invalid T-SQL for the fixed-width ones, which have no `max` form.
    /// The streamed path reads it the same way the materialized path does.
    #[test]
    fn dae_length_limit_rejects_a_zero_size_on_the_fixed_width_types() {
        for (c_type, sql_type) in [
            (SQL_C_BINARY, SQL_BINARY),
            (SQL_C_CHAR, SQL_CHAR),
            (SQL_C_WCHAR, SQL_WCHAR),
        ] {
            let err = dae_length_limit(c_type, sql_type, 0).unwrap_err();
            assert!(matches!(err, ParamBuildError::InvalidParameterSize(0)));
        }
    }

    /// The bound applies to the accumulated value, not to each chunk: an
    /// overflow can first appear on a chunk that is individually well inside
    /// the declaration. A per-chunk check would pass both of these.
    #[test]
    fn dae_limit_fit_measures_the_accumulated_total() {
        let limit = dae_length_limit(SQL_C_BINARY, SQL_VARBINARY, 4)
            .unwrap()
            .unwrap();

        // Each chunk is under the limit on its own; together they exceed it.
        assert_eq!(limit.fit(&[1, 2, 3], 0).unwrap(), (&[1, 2, 3][..], 3));
        assert_eq!(
            limit.fit(&[4, 5, 6], 3).unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    /// An overflow made entirely of padding is dropped rather than reported -
    /// the streamed counterpart of [`trim_zero_overflow`] and
    /// [`trim_blank_overflow`]. Anything else in the overflow is `22001`,
    /// wherever in it the first non-pad byte sits.
    #[test]
    fn dae_limit_fit_trims_padding_and_reports_anything_else() {
        let binary = dae_length_limit(SQL_C_BINARY, SQL_VARBINARY, 2)
            .unwrap()
            .unwrap();
        assert_eq!(binary.fit(&[1, 2, 0, 0], 0).unwrap(), (&[1, 2][..], 2));
        assert_eq!(
            binary.fit(&[1, 2, 0, 3], 0).unwrap_err(),
            ParamBuildError::StringTruncation
        );

        let narrow = dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 2)
            .unwrap()
            .unwrap();
        assert_eq!(narrow.fit(b"ab  ", 0).unwrap(), (&b"ab"[..], 2));
        assert_eq!(
            narrow.fit(b"abcd", 0).unwrap_err(),
            ParamBuildError::StringTruncation
        );

        // The wide pad is a whole UTF-16 blank, so a lone 0x20 byte is not one.
        let wide = dae_length_limit(SQL_C_WCHAR, SQL_WVARCHAR, 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            wide.fit(&[b'a', 0, b' ', 0], 0).unwrap(),
            (&[b'a', 0][..], 2)
        );
        assert_eq!(
            wide.fit(&[b'a', 0, b'b', 0], 0).unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    /// A narrow target is bounded by its encoded wire bytes.
    #[test]
    fn dae_limit_fit_measures_encoded_narrow_bytes() {
        let limit = dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 1)
            .unwrap()
            .unwrap();
        assert_eq!(limit.fit(&[0xE9], 0).unwrap(), (&[0xE9][..], 1));
        assert_eq!(
            limit.fit("é".as_bytes(), 0).unwrap_err(),
            ParamBuildError::StringTruncation
        );

        let limit = dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 4)
            .unwrap()
            .unwrap();
        assert_eq!(limit.fit(b"caf\xe9", 0).unwrap().1, 4);
        assert_eq!(
            limit.fit("café".as_bytes(), 0).unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    /// Split source characters are carried by `DaeTranscode`; the length limit
    /// only sees completed encoded bytes.
    #[test]
    fn encoded_dae_limit_needs_no_partial_source_units() {
        let limit = dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 2)
            .unwrap()
            .unwrap();
        assert!(limit.requires_encoded_input());
        assert!(!limit.carries_partial_units());
    }

    /// The pairings `park_dae_client` leaves without a transcode, so
    /// `SQLPutData` forwards their chunks borrowed instead of copying each one
    /// through a conversion that returns them unchanged. Binary is the case
    /// that matters most: streaming a large `varbinary(max)` is the canonical
    /// reason to use data-at-execution at all, and it never needs conversion.
    #[test]
    fn a_passthrough_pairing_needs_no_transcode() {
        let collation = SqlCollation::default();
        for (c_type, sql_type) in [
            (SQL_C_BINARY, SQL_VARBINARY),
            (SQL_C_BINARY, SQL_LONGVARBINARY),
            (SQL_C_WCHAR, SQL_WVARCHAR),
        ] {
            assert!(
                DaeTranscode::new(c_type, sql_type, collation).is_passthrough(),
                "{c_type} -> {sql_type} is already the wire's bytes"
            );
        }

        // A wideness mismatch does convert, so it keeps its transcode.
        assert!(
            !DaeTranscode::new(SQL_C_WCHAR, SQL_VARCHAR, collation).is_passthrough(),
            "a wide buffer against a narrow target has to be re-encoded"
        );
    }

    /// A wideness mismatch inside the character family *is* measurable, because
    /// the unit is the declaration's and the count is of the source: both
    /// `varchar(n)` and `nvarchar(n)` bound n UTF-16 units, exactly as
    /// `convert_character_sql` bounds them on the materialized path. Only the
    /// buffer's own width changes how those units are counted.
    #[test]
    fn dae_length_limit_measures_a_wideness_mismatch() {
        // UTF-8 source against a wide declaration: counted in UTF-16 units.
        for sql_type in [SQL_WVARCHAR, SQL_WCHAR, SQL_WLONGVARCHAR] {
            assert_eq!(
                dae_length_limit(SQL_C_CHAR, sql_type, 10).unwrap(),
                Some(DaeLengthLimit {
                    bound: DaeBound::Utf16Units(10),
                    pad_unit: b" ",
                }),
                "SQL_C_CHAR -> {sql_type} bounds 10 UTF-16 units of UTF-8"
            );
        }

        // UTF-16 source against a narrow declaration is measured after
        // transcoding, so its source width is irrelevant.
        for sql_type in [SQL_VARCHAR, SQL_CHAR, SQL_LONGVARCHAR] {
            assert_eq!(
                dae_length_limit(SQL_C_WCHAR, sql_type, 10).unwrap(),
                Some(DaeLengthLimit {
                    bound: DaeBound::EncodedBytes(10),
                    pad_unit: b" ",
                }),
                "SQL_C_WCHAR -> {sql_type} bounds 10 encoded bytes"
            );
        }
    }

    /// Cross-*family* is the pairing that genuinely cannot be measured here: a
    /// binary byte is not a character, so the two sides count different things
    /// and the bound is left to the close-time conversion.
    #[test]
    fn dae_length_limit_is_absent_across_families() {
        for (c_type, sql_type) in [
            (SQL_C_BINARY, SQL_VARCHAR),
            (SQL_C_BINARY, SQL_WVARCHAR),
            (SQL_C_CHAR, SQL_VARBINARY),
            (SQL_C_WCHAR, SQL_VARBINARY),
        ] {
            assert_eq!(
                dae_length_limit(c_type, sql_type, 10).unwrap(),
                None,
                "{c_type} -> {sql_type} counts different things on each side"
            );
        }
    }

    /// A buffered UDT is measured as its chunks arrive, not at close. Before
    /// this, `same_unit` recognised only `SqlFamily::Binary`, so the bound went
    /// unmeasured: a bounded UDT could accumulate without limit across
    /// `SQLPutData` calls and only learn of the overflow at `SQLParamData`.
    ///
    /// A zero-only overflow is *trimmed* here, unlike the materialized path,
    /// because msodbcsql is asymmetric between the two: `ValidatePutDataLength`
    /// routes a UDT through its `IsSQLBinary` arm and calls
    /// `CheckTrailingZeros` (`sqlccmd.cpp:11192-11215`), where `ParamToSQLType`
    /// has no such call for `SQL_UDT_MAPPED` (`sqlcfunc.cpp:2681-2696`).
    #[test]
    fn dae_limit_measures_a_bounded_udt() {
        let limit = dae_length_limit(SQL_C_BINARY, SQL_SS_UDT, 3)
            .unwrap()
            .expect("a bounded UDT must be measurable per chunk");
        assert_eq!(limit.bound, DaeBound::Bytes(3));

        // Within the declaration.
        assert_eq!(limit.fit(&[1, 2, 3], 0).unwrap().0, &[1, 2, 3]);
        // One byte past it, reported on this call rather than at close.
        assert_eq!(
            limit.fit(&[1, 2, 3, 4], 0).unwrap_err(),
            ParamBuildError::StringTruncation
        );
        // Zero padding past it is trimmed, matching the reference's DAE arm.
        assert_eq!(limit.fit(&[1, 2, 3, 0], 0).unwrap().0, &[1, 2, 3]);
        // The bound is against the accumulated total, not the chunk alone.
        assert_eq!(
            limit.fit(&[4], 3).unwrap_err(),
            ParamBuildError::StringTruncation
        );

        // `SQL_SS_LENGTH_UNLIMITED` leaves it unbounded, as on the
        // materialized path.
        assert_eq!(dae_length_limit(SQL_C_BINARY, SQL_SS_UDT, 0).unwrap(), None);

        // The declaration is still capped at `SQL_PREC_UDT`, which matters
        // because `SQL_DESC_LENGTH` can be written straight onto the IPD
        // without passing `parameter_column_size_is_valid`.
        assert_eq!(
            dae_length_limit(SQL_C_BINARY, SQL_SS_UDT, 20_000)
                .unwrap()
                .expect("still bounded")
                .bound,
            DaeBound::Bytes(8000)
        );
    }

    /// Once the budget is spent every later chunk must be padding, and the
    /// trimmed length is what the total advances by - so padding dropped at the
    /// boundary does not consume the declaration's remaining room.
    #[test]
    fn dae_limit_fit_admits_only_padding_past_the_budget() {
        let limit = dae_length_limit(SQL_C_BINARY, SQL_VARBINARY, 2)
            .unwrap()
            .unwrap();
        assert!(limit.fit(&[0, 0], 2).unwrap().0.is_empty());
        assert_eq!(
            limit.fit(&[0, 1], 2).unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    /// A value split at an odd byte across two `SQLPutData` calls reassembles
    /// exactly. The half unit the first chunk ends on is carried, not dropped:
    /// dropping it would shift the rest of the value off the code-unit grid, so
    /// "abc" split as `[61 00 62]` + `[00 63 00]` would arrive as
    /// `U+0061 U+6300` -- a different character, with no diagnostic.
    #[test]
    fn dae_limit_fit_reassembles_a_value_split_at_an_odd_byte() {
        let wide = dae_length_limit(SQL_C_WCHAR, SQL_WVARCHAR, 10)
            .unwrap()
            .unwrap();
        let mut carry = Vec::new();
        let mut got = Vec::new();
        let mut consumed_total = 0;
        for chunk in [&[0x61u8, 0x00, 0x62][..], &[0x00, 0x63, 0x00][..]] {
            let (kept, consumed) = wide.fit_chunk(&mut carry, chunk, consumed_total).unwrap();
            got.extend_from_slice(&kept);
            consumed_total += consumed;
        }
        got.extend_from_slice(&std::mem::take(&mut carry));
        assert_eq!(
            got,
            vec![0x61, 0x00, 0x62, 0x00, 0x63, 0x00],
            "the split code unit must be reassembled, not dropped"
        );
    }

    #[test]
    fn dae_reservation_capacity_overflow_maps_to_hy001() {
        let error = reserve_dae_buffer(&mut Vec::new(), usize::MAX).unwrap_err();
        assert_eq!(error, ParamBuildError::MemoryAllocation);
        assert_eq!(error.diag().state, ERR_MEMORY_ALLOCATION.state);
    }

    #[test]
    fn buffered_dae_binding_repoints_both_indicator_pointers() {
        let mut stale_indicator = SQL_NULL_DATA;
        let mut stale_octet_length = SQL_DATA_AT_EXEC;
        let mut binding = param(SQL_C_CHAR, std::ptr::null_mut(), &mut stale_indicator);
        binding.sql_type = SQL_INTEGER;
        binding.octet_length_ptr = &raw mut stale_octet_length;

        let mut buffered_length = 2;
        let synthetic = buffered_dae_binding(&binding, b"42", &mut buffered_length);
        assert_eq!(synthetic.strlen_or_ind_ptr, &raw mut buffered_length);
        assert_eq!(synthetic.octet_length_ptr, &raw mut buffered_length);
        assert_eq!(
            unsafe { bound_param_to_value(&synthetic) }.unwrap().0,
            SqlType::Int(Some(42))
        );
    }

    /// `fit` is the single-call primitive: it measures whole units only, so a
    /// chunk ending part-way through a `SQL_C_WCHAR` code unit is measured
    /// without its stray byte. Measuring that byte instead would put every later
    /// chunk one byte off the application's code-unit grid, so a following
    /// `[0x00, 0x20]` would be read as half of one blank plus half of the next
    /// and reported `22001`.
    ///
    /// This floors the *measurement* only, matching msodbcsql's
    /// `cbValue &= ~(SQLULEN)1` (`odbc/sqlccmd.cpp:10931`), which masks a local
    /// copy used for the length check after the bytes have already been pushed.
    /// Neither driver drops the byte from the value: msodbcsql streams it, and
    /// multi-call callers here go through [`DaeLengthLimit::fit_chunk`], which
    /// carries the split byte into the next chunk, with
    /// the caller releasing a trailing partial unit.
    #[test]
    fn dae_limit_fit_measures_whole_units_only() {
        let wide = dae_length_limit(SQL_C_WCHAR, SQL_WVARCHAR, 1)
            .unwrap()
            .unwrap();
        // The trailing 0x20 is not counted, so "a" fits and nothing overflows.
        assert_eq!(wide.fit(&[b'a', 0, b' '], 0).unwrap(), (&[b'a', 0][..], 2));
        // Same for a stray byte that could not have been padding.
        assert_eq!(wide.fit(&[b'a', 0, b'z'], 0).unwrap(), (&[b'a', 0][..], 2));
        // A whole blank past the bound is still trimmed as padding.
        assert_eq!(
            wide.fit(&[b'a', 0, b' ', 0], 0).unwrap(),
            (&[b'a', 0][..], 2)
        );
        // And a whole non-blank unit past the bound is still 22001.
        assert_eq!(
            wide.fit(&[b'a', 0, b'z', 0], 0).unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    /// A pad unit split across two `SQLPutData` calls is still padding. The
    /// first chunk can end on the `0x20` of a UTF-16 blank whose `0x00` arrives
    /// next, so a trailing partial unit that is a prefix of the pad is trimmed
    /// with the rest of it rather than reported - rejecting it would fail a
    /// value whose overflow is entirely blanks purely because of where the chunk
    /// boundary fell. A partial unit that is *not* a pad prefix is still
    /// `22001`.
    #[test]
    fn dae_limit_fit_accepts_a_pad_unit_split_across_chunks() {
        let narrow = dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 2)
            .unwrap()
            .unwrap();
        // A narrow pad unit is one byte, so no chunk can split it: blanks past
        // the bound are trimmed wherever the boundary falls.
        assert_eq!(narrow.fit(b"ab ", 0).unwrap(), (&b"ab"[..], 2));
        assert_eq!(narrow.fit(b"  ", 2).unwrap().0, &b""[..]);
        assert_eq!(
            narrow.fit(b" x", 2).unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    /// Every pairing the materialized path can convert is now supplyable at
    /// execution: the ones whose encoding cannot be settled chunk-wise buffer
    /// and take that path rather than being refused (AB#47590).
    #[test]
    fn cross_family_dae_is_accepted() {
        // A cross-family pairing whose target is PLP-framable streams, with the
        // encoding difference handled per chunk by `DaeTranscode`.
        for (c_type, sql_type) in [
            (SQL_C_CHAR, SQL_WVARCHAR),
            (SQL_C_CHAR, SQL_WLONGVARCHAR),
            (SQL_C_WCHAR, SQL_VARCHAR),
            (SQL_C_WCHAR, SQL_LONGVARCHAR),
            (SQL_C_BINARY, SQL_VARCHAR),
            (SQL_C_CHAR, SQL_VARBINARY),
        ] {
            assert!(
                matches!(dae_plan(c_type, sql_type, None), Ok(DaePlan::Stream(_))),
                "{c_type} -> {sql_type} should stream"
            );
        }

        // The rest are collected and converted whole, rather than refused as
        // they were before.
        for (c_type, sql_type) in [
            (SQL_C_CHAR, SQL_WCHAR),
            (SQL_C_WCHAR, SQL_CHAR),
            (SQL_C_CHAR, SQL_INTEGER),
            (SQL_C_WCHAR, SQL_BIGINT),
        ] {
            assert_eq!(
                dae_plan(c_type, sql_type, None),
                Ok(DaePlan::Buffer),
                "{c_type} -> {sql_type} should buffer"
            );
        }

        assert_eq!(
            dae_plan(SQL_C_CHAR, SQL_SS_VECTOR, None),
            Ok(DaePlan::Buffer)
        );
    }

    /// The pairing this driver used to reject with `HYC00`: a wide C type
    /// streamed against a narrow SQL type, or the reverse. mssql-python binds
    /// every character parameter's data-at-execution path as `SQL_C_WCHAR`,
    /// including narrow (ASCII) values, so this is the ordinary shape for any
    /// bound string over ~4000 characters (AB#47709's follow-up).
    ///
    /// It streams like any other PLP-framable pairing; the encoding difference
    /// is handled per chunk by [`DaeTranscode`] rather than by refusing it.
    #[test]
    fn wideness_mismatched_dae_streams_and_transcodes() {
        for (c_type, sql_type, streamed) in [
            (SQL_C_WCHAR, SQL_VARCHAR, StreamedSqlType::VarcharMax),
            (SQL_C_WCHAR, SQL_LONGVARCHAR, StreamedSqlType::VarcharMax),
            (SQL_C_CHAR, SQL_WVARCHAR, StreamedSqlType::NVarcharMax),
            (SQL_C_CHAR, SQL_WLONGVARCHAR, StreamedSqlType::NVarcharMax),
        ] {
            assert_eq!(
                dae_plan(c_type, sql_type, None),
                Ok(DaePlan::Stream(streamed)),
                "{c_type} -> {sql_type}"
            );
            assert!(
                !DaeTranscode::new(c_type, sql_type, utf8_collation()).is_passthrough(),
                "{c_type} -> {sql_type} must re-encode rather than pass through"
            );
        }
    }

    /// The wire type follows the *declared* `ParameterType`, not the C type --
    /// otherwise a narrow column would receive UTF-16LE bytes under a wide
    /// declaration, or vice versa, regardless of transcoding.
    #[test]
    fn transcode_wide_round_trips() {
        let wide_bytes: Vec<u8> = "caf\u{e9}"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let transcode = DaeTranscode::new(SQL_C_WCHAR, SQL_VARCHAR, utf8_collation());
        let narrow = run_transcode(&transcode, &[&wide_bytes]).0;
        assert_eq!(String::from_utf8(narrow).unwrap(), "caf\u{e9}");

        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_WVARCHAR, utf8_collation());
        let wide = run_transcode(&transcode, &["caf\u{e9}".as_bytes()]).0;
        let wide_units: Vec<u16> = wide
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| u16::from_le_bytes(*p))
            .collect();
        assert_eq!(String::from_utf16(&wide_units).unwrap(), "caf\u{e9}");
    }

    /// The narrow direction has to land on the *connection's* collation, not
    /// this driver's own UTF-8 C-side convention -- otherwise a non-ASCII
    /// value silently corrupts under any collation that isn't itself UTF-8.
    /// Windows-1252 encodes 'é' as the single byte 0xE9; naive UTF-8
    /// passthrough would instead send 0xC3 0xA9, mojibake to a server
    /// expecting Windows-1252.
    #[test]
    fn transcode_narrow_uses_the_connection_collation() {
        let wide_bytes: Vec<u8> = "caf\u{e9}"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let transcode = DaeTranscode::new(SQL_C_WCHAR, SQL_VARCHAR, windows_1252_collation());
        let narrow = run_transcode(&transcode, &[&wide_bytes]).0;
        assert_eq!(narrow, b"caf\xe9");

        // Same for a narrow C buffer: `SQL_C_CHAR` is UTF-8 by this driver's
        // convention, which is not a wire encoding.
        let transcode = DaeTranscode::new(SQL_C_CHAR, SQL_VARCHAR, windows_1252_collation());
        let narrow = run_transcode(&transcode, &["caf\u{e9}".as_bytes()]).0;
        assert_eq!(narrow, b"caf\xe9");
    }

    /// Parity registry entry 60: `SQL_C_WCHAR` input converted to `varchar` or
    /// `text` drops an odd trailing byte without reporting a loss, whole or
    /// split across `SQLPutData` calls.
    #[test]
    fn transcode_wide_to_narrow_drops_an_odd_trailing_byte() {
        let abc: Vec<u8> = "abc".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let odd = &abc[..5];
        for sql_type in [SQL_VARCHAR, SQL_LONGVARCHAR] {
            let transcode = DaeTranscode::new(SQL_C_WCHAR, sql_type, windows_1252_collation());
            for chunks in [vec![odd], vec![&odd[..3], &odd[3..]]] {
                assert_eq!(
                    run_transcode(&transcode, &chunks),
                    (b"ab".to_vec(), false),
                    "SQL type {sql_type}, {} chunks",
                    chunks.len()
                );
            }
        }
    }

    /// Wide ASCII bound to a narrow target reuses the buffer it was read into
    /// (AB#52238). The pointer check fails if the conversion allocates again.
    #[test]
    fn wide_ascii_to_narrow_reuses_the_read_buffer() {
        let wide: Vec<u8> = [0x61u16, 0, 0x7E, 0x7F]
            .iter()
            .flat_map(|unit| unit.to_le_bytes())
            .chain([0x62])
            .collect();
        let source = wide.as_ptr();
        let AppText::Utf8(narrow) = AppText::Utf16(wide).transcode(false) else {
            panic!("a narrow target transcodes to UTF-8");
        };
        assert_eq!(narrow, b"a\0\x7e\x7f");
        assert_eq!(narrow.as_ptr(), source);
    }

    /// Anything outside ASCII takes the decoder, wherever it sits: the first
    /// unit, the last, a low byte at 0x80, a high byte with an ASCII low byte,
    /// and a lone surrogate (repaired to U+FFFD), each with an odd tail byte.
    /// The ASCII prefix before it is kept as compacted, and a surrogate pair
    /// straight after that prefix still decodes whole.
    #[test]
    fn wide_non_ascii_to_narrow_decodes() {
        for (units, expected) in [
            (vec![0x00E9, 0x61], "\u{e9}a"),
            (vec![0x61, 0x00E9], "a\u{e9}"),
            (vec![0x61, 0x0080], "a\u{80}"),
            (vec![0x0161, 0x61], "\u{161}a"),
            (vec![0x61, 0xD800, 0x62], "a\u{fffd}b"),
            (vec![0x61, 0x62, 0x63, 0x00E9, 0x64, 0x65], "abc\u{e9}de"),
            (vec![0x61, 0x62, 0xD83D, 0xDE00, 0x63], "ab\u{1f600}c"),
        ] {
            let wide: Vec<u8> = units
                .iter()
                .flat_map(|unit: &u16| unit.to_le_bytes())
                .chain([0x41])
                .collect();
            let AppText::Utf8(narrow) = AppText::Utf16(wide).transcode(false) else {
                panic!("a narrow target transcodes to UTF-8");
            };
            assert_eq!(narrow, expected.as_bytes(), "units {units:04X?}");
        }
    }

    fn utf8_collation() -> SqlCollation {
        SqlCollation {
            info: 0,
            lcid_language_id: 0,
            col_flags: 0x40, // fUTF8
            sort_id: 0,
        }
    }

    fn windows_1252_collation() -> SqlCollation {
        SqlCollation {
            info: 0x0409, // US English LCID -> Windows-1252
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 0,
        }
    }

    /// A parameter that reaches value conversion still carrying a
    /// data-at-execution indicator was never staged for streaming. That is a
    /// driver bug, so it maps to a driver error rather than "not implemented".
    #[test]
    fn data_at_exec_not_staged_maps_to_a_driver_error() {
        assert_eq!(
            ParamBuildError::DataAtExecNotStaged.diag().state,
            ERR_DATA_AT_EXEC_NOT_STAGED.state
        );
    }

    #[test]
    fn internal_conversion_failure_maps_to_a_driver_error() {
        let diag = ParamBuildError::Value(ConvError::Internal).diag();
        assert_eq!(diag.state, ERR_INTERNAL_CONVERSION.state);
        assert_eq!(diag.text, ERR_INTERNAL_CONVERSION.text);
    }

    #[test]
    fn wchar_explicit_length_becomes_nvarchar() {
        let mut buf: Vec<u16> = "hi".encode_utf16().collect();
        let mut ind: SqlLen = (buf.len() * 2) as SqlLen;
        let mut p = param(SQL_C_WCHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_WVARCHAR;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::NVarcharMax(Some(s)) => assert_eq!(s.to_utf8_string(), "hi"),
            other => panic!("expected NVarcharMax(Some), got {other:?}"),
        }
    }

    /// Binds `bytes` under `sql_type`/`column_size` and returns the wire value.
    fn convert_binary(
        sql_type: SqlSmallInt,
        column_size: usize,
        bytes: &[u8],
    ) -> Result<SqlType, ParamBuildError> {
        let mut buf = bytes.to_vec();
        let mut ind: SqlLen = buf.len() as SqlLen;
        let mut p = param(SQL_C_BINARY, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = sql_type;
        p.column_size = column_size;
        unsafe { bound_param_to_value(&p) }.map(|(value, _)| value)
    }

    /// The wire type follows `ParameterType` and `ColumnSize`, as it does for
    /// the character families - previously every binary value went out as
    /// `varbinary(max)` whatever the application declared.
    #[test]
    fn parameter_type_names_the_binary_wire_type() {
        let value = convert_binary(SQL_BINARY, 4, &[1, 2, 3, 4]).unwrap();
        assert_eq!(value, SqlType::Binary(Some(vec![1, 2, 3, 4]), 4));

        let value = convert_binary(SQL_VARBINARY, 4, &[1, 2]).unwrap();
        assert_eq!(value, SqlType::VarBinary(Some(vec![1, 2]), 4));

        // 0 is the `max` spelling for the variable-length type, as it is for
        // `varchar`/`nvarchar`.
        let value = convert_binary(SQL_VARBINARY, 0, &[1, 2]).unwrap();
        assert_eq!(value, SqlType::VarBinaryMax(Some(vec![1, 2])));

        let value = convert_binary(SQL_LONGVARBINARY, 16, &[1, 2]).unwrap();
        assert_eq!(value, SqlType::Image(Some(vec![1, 2])));
    }

    /// Overflow that is entirely `0x00` is padding and is dropped silently -
    /// `CheckTrailingZeros` (`sqlccnvt.cpp:8690`) returning FALSE at
    /// `sqlcfunc.cpp:2611`. The blank-padding character rule, one byte value over.
    #[test]
    fn an_all_zero_binary_overflow_is_trimmed_silently() {
        let value = convert_binary(SQL_VARBINARY, 4, &[1, 2, 3, 4, 0, 0, 0]).unwrap();
        assert_eq!(value, SqlType::VarBinary(Some(vec![1, 2, 3, 4]), 4));

        let value = convert_binary(SQL_BINARY, 2, &[0xAB, 0xCD, 0, 0]).unwrap();
        assert_eq!(value, SqlType::Binary(Some(vec![0xAB, 0xCD]), 2));

        // `image` is the only arm where the declared type is unbounded and the
        // enforced bound is not, so the trim has to be asserted separately from
        // the declaration.
        let value = convert_binary(SQL_LONGVARBINARY, 2, &[1, 2, 0, 0]).unwrap();
        assert_eq!(value, SqlType::Image(Some(vec![1, 2])));
    }

    /// Any non-zero byte past the declared length is data, so it is `22001`
    /// rather than a silent loss.
    #[test]
    fn a_binary_overflow_carrying_data_is_22001() {
        assert_eq!(
            convert_binary(SQL_VARBINARY, 4, &[1, 2, 3, 4, 5]),
            Err(ParamBuildError::StringTruncation)
        );
        assert_eq!(
            convert_binary(SQL_BINARY, 2, &[1, 2, 3]),
            Err(ParamBuildError::StringTruncation)
        );
        assert_eq!(
            convert_binary(SQL_LONGVARBINARY, 2, &[1, 2, 3]),
            Err(ParamBuildError::StringTruncation)
        );
    }

    /// The scan stops at the first non-pad byte wherever it sits, so an overflow
    /// that is *mostly* zero still errors. The character equivalent of this case
    /// was missed once and only caught by mutation testing.
    #[test]
    fn a_partially_zero_binary_overflow_is_22001() {
        // Non-zero byte first in the overflow, then padding.
        assert_eq!(
            convert_binary(SQL_VARBINARY, 3, &[1, 2, 3, 9, 0, 0]),
            Err(ParamBuildError::StringTruncation)
        );
        // Padding first, then a non-zero byte at the very end.
        assert_eq!(
            convert_binary(SQL_VARBINARY, 3, &[1, 2, 3, 0, 0, 9]),
            Err(ParamBuildError::StringTruncation)
        );
        // A non-zero byte in the middle of the overflow.
        assert_eq!(
            convert_binary(SQL_VARBINARY, 3, &[1, 2, 3, 0, 9, 0]),
            Err(ParamBuildError::StringTruncation)
        );
    }

    /// A value at exactly the declared length is untouched, and a zero *inside*
    /// it is data rather than padding.
    #[test]
    fn a_binary_value_that_fits_keeps_its_interior_zeros() {
        let value = convert_binary(SQL_VARBINARY, 4, &[1, 0, 0, 2]).unwrap();
        assert_eq!(value, SqlType::VarBinary(Some(vec![1, 0, 0, 2]), 4));

        // Shorter than the declaration is not padded anywhere in this driver:
        // `is_fixed_length` is false for every RPC type, so `serialize_bytes`
        // sends the value's own length and the server pads to `binary(n)`.
        let value = convert_binary(SQL_BINARY, 4, &[1, 2]).unwrap();
        assert_eq!(value, SqlType::Binary(Some(vec![1, 2]), 4));
    }

    /// An empty buffer never overflows. msodbcsql guards the whole check with
    /// `cbData > 0` (`sqlcfunc.cpp:2603`), which only bites when the bound is
    /// itself 0; no binding reaches this function that way, since `SQL_VARBINARY`
    /// 0 means `max` and the other two reject 0 at bind. The second case below
    /// constructs that unreachable pairing directly, so the zero-bound arm is
    /// covered even though the API cannot produce it.
    #[test]
    fn an_empty_binary_value_is_never_truncated() {
        let value = convert_binary(SQL_VARBINARY, 4, &[]).unwrap();
        assert_eq!(value, SqlType::VarBinary(Some(Vec::new()), 4));

        let value = convert_binary(SQL_LONGVARBINARY, 0, &[]).unwrap();
        assert_eq!(value, SqlType::Image(Some(Vec::new())));
    }

    /// `ColumnSize` past the non-`max` bound widens to `max` here, matching
    /// `variable_length` and `RpcParameter::get_sql_name`.
    ///
    /// **Not reachable through the API**: `parameter_column_size_is_valid` caps
    /// `SQL_VARBINARY` at 8000, so `SQLBindParameter` answers `HY104` first - as
    /// `ColumnSizeAtTheNonMaxBoundary` asserts end to end. This pins the
    /// converter's own contract, nothing more.
    #[test]
    fn an_oversized_varbinary_column_size_widens_to_max() {
        let value = convert_binary(SQL_VARBINARY, SQL_PREC_BIGCHARBINARY, &[1, 2]).unwrap();
        assert_eq!(value, SqlType::VarBinary(Some(vec![1, 2]), 8000));

        let value = convert_binary(SQL_VARBINARY, SQL_PREC_BIGCHARBINARY + 1, &[1, 2]).unwrap();
        assert_eq!(value, SqlType::VarBinaryMax(Some(vec![1, 2])));
    }

    /// `binary(0)` is not legal T-SQL and has no `max` spelling, so it is
    /// `HY104` - the same line `char`/`nchar` draw, and the same one msodbcsql
    /// draws at bind time (`sqlcdesc.cpp:11783` groups `SQL_BINARY` with
    /// `SQL_CHAR` through `CheckSqlPrec`).
    #[test]
    fn a_zero_column_size_on_fixed_binary_is_rejected() {
        assert_eq!(
            convert_binary(SQL_BINARY, 0, &[1, 2]),
            Err(ParamBuildError::InvalidParameterSize(0))
        );
        assert_eq!(
            convert_binary(SQL_BINARY, SQL_PREC_BIGCHARBINARY + 1, &[1, 2]),
            Err(ParamBuildError::InvalidParameterSize(
                SQL_PREC_BIGCHARBINARY + 1
            ))
        );
    }

    /// Binds `text` under `sql_type`/`column_size` and returns the wire value.
    fn convert_char(
        c_type: SqlSmallInt,
        sql_type: SqlSmallInt,
        column_size: usize,
        text: &str,
    ) -> Result<SqlType, ParamBuildError> {
        let mut narrow: Vec<u8>;
        let mut wide: Vec<u16>;
        let (ptr, byte_len) = if c_type == SQL_C_WCHAR {
            wide = text.encode_utf16().collect();
            let len = wide.len() * size_of::<u16>();
            (wide.as_mut_ptr() as *mut c_void, len)
        } else {
            narrow = text.as_bytes().to_vec();
            let len = narrow.len();
            (narrow.as_mut_ptr() as *mut c_void, len)
        };
        let mut ind: SqlLen = byte_len as SqlLen;
        let mut p = param(c_type, ptr, &mut ind);
        p.sql_type = sql_type;
        p.column_size = column_size;
        unsafe { bound_param_to_value(&p) }.map(|(value, _)| value)
    }

    /// One buffer, six declarations: as with the integer quadrant, the wire type
    /// follows `ParameterType`, not the C type that happened to be bound.
    #[test]
    fn parameter_type_names_the_character_wire_type() {
        let cases: &[(SqlSmallInt, SqlType)] = &[
            (SQL_CHAR, SqlType::Char(None, 8)),
            (SQL_VARCHAR, SqlType::Varchar(None, 8)),
            (SQL_LONGVARCHAR, SqlType::Text(None)),
            (SQL_WCHAR, SqlType::NChar(None, 8)),
            (SQL_WVARCHAR, SqlType::NVarchar(None, 8)),
            (SQL_WLONGVARCHAR, SqlType::NText(None)),
        ];
        for c_type in [SQL_C_CHAR, SQL_C_WCHAR] {
            for (sql_type, expected) in cases {
                let value = convert_char(c_type, *sql_type, 8, "abc").unwrap();
                assert_eq!(
                    std::mem::discriminant(&value),
                    std::mem::discriminant(expected),
                    "{c_type} -> {sql_type} named the wrong wire type: {value:?}"
                );
            }
        }
    }

    /// A cross-family pairing transcodes instead of being rejected, and the
    /// payload survives the round trip in both directions.
    #[test]
    fn cross_family_pairings_transcode() {
        let text = "caf\u{e9} \u{2615}";
        match convert_char(SQL_C_CHAR, SQL_WVARCHAR, 0, text).unwrap() {
            SqlType::NVarcharMax(Some(s)) => assert_eq!(s.to_utf8_string(), text),
            other => panic!("expected NVarcharMax(Some), got {other:?}"),
        }
        match convert_char(SQL_C_WCHAR, SQL_VARCHAR, 0, text).unwrap() {
            SqlType::VarcharMax(Some(s)) => assert_eq!(s.to_utf8_string(), text),
            other => panic!("expected VarcharMax(Some), got {other:?}"),
        }
    }

    /// `ColumnSize == 0` is the unbounded sentinel, so a `varchar` parameter
    /// widens to `varchar(max)` rather than declaring a zero length.
    #[test]
    fn unbounded_column_size_selects_the_max_types() {
        assert!(matches!(
            convert_char(SQL_C_CHAR, SQL_VARCHAR, 0, "abc").unwrap(),
            SqlType::VarcharMax(Some(_))
        ));
        assert!(matches!(
            convert_char(SQL_C_WCHAR, SQL_WVARCHAR, 0, "abc").unwrap(),
            SqlType::NVarcharMax(Some(_))
        ));
    }

    /// `ColumnSize` past the non-`max` ceiling also means `max`, and the ceiling
    /// itself still declares a bounded length.
    ///
    /// The `+ 1` cases pin the internal contract only: `SQLBindParameter`
    /// rejects them with `HY104` first (`parameter_column_size_is_valid`), so
    /// they are unreachable through the API. `variable_length` is deliberately
    /// laxer than the gate - see its doc comment.
    #[test]
    fn column_size_at_and_past_the_ceiling() {
        assert!(matches!(
            convert_char(SQL_C_CHAR, SQL_VARCHAR, SQL_PREC_BIGCHARBINARY, "abc").unwrap(),
            SqlType::Varchar(_, 8000)
        ));
        assert!(matches!(
            convert_char(SQL_C_CHAR, SQL_VARCHAR, SQL_PREC_BIGCHARBINARY + 1, "abc").unwrap(),
            SqlType::VarcharMax(_)
        ));
        assert!(matches!(
            convert_char(SQL_C_WCHAR, SQL_WVARCHAR, SQL_PREC_NCHAR, "abc").unwrap(),
            SqlType::NVarchar(_, 4000)
        ));
        assert!(matches!(
            convert_char(SQL_C_WCHAR, SQL_WVARCHAR, SQL_PREC_NCHAR + 1, "abc").unwrap(),
            SqlType::NVarcharMax(_)
        ));
    }

    /// Overflow that is not all blanks is an error, not a silent trim.
    #[test]
    fn overlong_value_is_22001() {
        for c_type in [SQL_C_CHAR, SQL_C_WCHAR] {
            for sql_type in [SQL_CHAR, SQL_VARCHAR, SQL_WCHAR, SQL_WVARCHAR] {
                let err = convert_char(c_type, sql_type, 3, "abcd").unwrap_err();
                assert!(
                    matches!(err, ParamBuildError::StringTruncation),
                    "{c_type} -> {sql_type} gave {err:?}"
                );
                assert_eq!(err.diag().state, *b"22001");
            }
        }
    }

    /// The cross-family boundary, which `overlong_value_is_22001` only pins from
    /// the failing side: exactly at the limit converts, one unit past is `22001`.
    #[test]
    fn cross_family_boundary_is_exact() {
        for (c_type, sql_type) in [
            (SQL_C_CHAR, SQL_WVARCHAR),
            (SQL_C_WCHAR, SQL_VARCHAR),
            (SQL_C_CHAR, SQL_WCHAR),
            (SQL_C_WCHAR, SQL_CHAR),
        ] {
            assert!(
                convert_char(c_type, sql_type, 3, "abc").is_ok(),
                "{c_type} -> {sql_type} rejected a value that exactly fits"
            );
            assert_eq!(
                convert_char(c_type, sql_type, 3, "abcd").unwrap_err(),
                ParamBuildError::StringTruncation,
                "{c_type} -> {sql_type} accepted one unit past the limit"
            );
        }
    }

    /// The early conversion check uses UTF-16 units. RPC preflight later
    /// applies the narrow target's exact collation-byte bound.
    #[test]
    fn an_astral_char_costs_two_units_but_four_bytes() {
        let emoji = "\u{1F600}";
        match convert_char(SQL_C_WCHAR, SQL_CHAR, 2, emoji).unwrap() {
            SqlType::Char(Some(s), 2) => {
                assert_eq!(s.to_utf8_string(), emoji);
                assert_eq!(s.to_utf8_string().len(), 4);
            }
            other => panic!("expected Char(Some, 2), got {other:?}"),
        }
        assert_eq!(
            convert_char(SQL_C_WCHAR, SQL_CHAR, 1, emoji).unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    /// Malformed narrow input is repaired before the early unit check. RPC
    /// preflight later measures the repaired value in collation bytes.
    #[test]
    fn invalid_utf8_at_the_limit_grows_past_it() {
        // Three bytes into a limit of three never reaches the measurement: the
        // byte-count short-circuit settles it, because no UTF-8 buffer yields
        // more UTF-16 units than bytes. RPC preflight catches any encoded-byte
        // growth before the value reaches the wire.
        let mut buf: Vec<u8> = vec![b'a', b'b', 0xFF];
        let mut ind: SqlLen = buf.len() as SqlLen;
        let mut p = param(SQL_C_CHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_VARCHAR;
        p.column_size = 3;

        match unsafe { bound_param_to_value(&p) }.unwrap().0 {
            SqlType::Varchar(Some(s), 3) => {
                assert_eq!(s.to_utf8_string(), "ab\u{FFFD}");
                assert_eq!(s.to_utf8_string().len(), 5);
            }
            other => panic!("expected Varchar(Some, 3), got {other:?}"),
        }

        // One byte longer does reach the measurement, and it counts the repaired
        // form: four bytes become four UTF-16 units, one past the limit, and the
        // overflowing byte is not a blank.
        let mut buf: Vec<u8> = vec![b'a', b'b', b'c', 0xFF];
        let mut ind: SqlLen = buf.len() as SqlLen;
        let mut p = param(SQL_C_CHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_VARCHAR;
        p.column_size = 3;
        assert_eq!(
            unsafe { bound_param_to_value(&p) },
            Err(ParamBuildError::StringTruncation)
        );
    }

    /// Overflowing *blanks* are dropped without a diagnostic - msodbcsql checks
    /// the overflow with `CheckTrailingChars` before raising `22001`.
    #[test]
    fn overflowing_blanks_are_trimmed_silently() {
        match convert_char(SQL_C_CHAR, SQL_VARCHAR, 3, "abc   ").unwrap() {
            SqlType::Varchar(Some(s), 3) => assert_eq!(s.to_utf8_string(), "abc"),
            other => panic!("expected Varchar(Some, 3), got {other:?}"),
        }
        match convert_char(SQL_C_WCHAR, SQL_WVARCHAR, 3, "abc ").unwrap() {
            SqlType::NVarchar(Some(s), 3) => assert_eq!(s.to_utf8_string(), "abc"),
            other => panic!("expected NVarchar(Some, 3), got {other:?}"),
        }
    }

    /// The blank check covers the *whole* overflow, not just its first unit. An
    /// overflow that merely starts with a blank is still truncation; dropping it
    /// would lose the non-blank tail silently. Without this the every-test-blank
    /// or every-test-non-blank split leaves the `any` untested as a whole-region
    /// check - weakening it to inspect one unit passes the rest of the suite.
    #[test]
    fn a_partially_blank_overflow_is_truncation() {
        for (c_type, sql_type) in [
            (SQL_C_CHAR, SQL_VARCHAR),
            (SQL_C_CHAR, SQL_WVARCHAR),
            (SQL_C_WCHAR, SQL_WVARCHAR),
            (SQL_C_WCHAR, SQL_VARCHAR),
        ] {
            assert_eq!(
                convert_char(c_type, sql_type, 2, "ab c").unwrap_err(),
                ParamBuildError::StringTruncation,
                "c_type {c_type} -> sql_type {sql_type}"
            );
        }
    }

    /// Trimming a narrow source mixes units - `overflow` counts UTF-16 units,
    /// `keep` is a byte offset - which holds only because a blank is one byte
    /// and never a UTF-8 continuation byte. Multibyte content is what would
    /// expose it, against either target family.
    #[test]
    fn a_multibyte_narrow_source_trims_blanks_on_a_char_boundary() {
        match convert_char(SQL_C_CHAR, SQL_WVARCHAR, 1, "\u{e9}   ").unwrap() {
            SqlType::NVarchar(Some(s), 1) => assert_eq!(s.to_utf8_string(), "\u{e9}"),
            other => panic!("expected NVarchar(Some, 1), got {other:?}"),
        }
        match convert_char(SQL_C_CHAR, SQL_VARCHAR, 1, "\u{e9}   ").unwrap() {
            SqlType::Varchar(Some(s), 1) => assert_eq!(s.to_utf8_string(), "\u{e9}"),
            other => panic!("expected Varchar(Some, 1), got {other:?}"),
        }
    }

    /// A wide source is measured in its own UTF-16 units for *both* families -
    /// msodbcsql assumes one byte per `WCHAR` for a narrow target rather than
    /// encoding to find out. Counting the transcoded UTF-8 instead would falsely
    /// reject values that fit: `varchar(n)` bounds collation bytes, and under a
    /// single-byte collation "caf\u{e9}" is four of them, not five. The narrow
    /// source is now held to the same unit for the same reason.
    #[test]
    fn a_wide_source_is_measured_in_utf16_units_for_both_families() {
        let text = "caf\u{e9}";
        assert!(convert_char(SQL_C_WCHAR, SQL_VARCHAR, 4, text).is_ok());
        assert!(convert_char(SQL_C_WCHAR, SQL_WVARCHAR, 4, text).is_ok());
        assert_eq!(
            convert_char(SQL_C_WCHAR, SQL_VARCHAR, 3, text).unwrap_err(),
            ParamBuildError::StringTruncation
        );
    }

    /// Both character C types measure the same value alike, so a binding one
    /// accepts the other cannot reject.
    ///
    /// Counting a narrow source's UTF-8 bytes put them in disagreement:
    /// "caf\u{e9}" fitted a `varchar(4)` as `SQL_C_WCHAR` and was `22001` as
    /// `SQL_C_CHAR`, on data the server accepts - bound one character longer it
    /// reaches the server and `LEN` returns 4.
    #[test]
    fn both_character_c_types_measure_a_value_alike() {
        // The astral case is why the unit is UTF-16 rather than `char`: one
        // character but two units, so counting characters would have left the
        // two C types disagreeing here instead.
        for text in ["caf\u{e9}", "\u{2615}\u{2615}\u{2615}", "\u{1F600}"] {
            let units = text.encode_utf16().count();
            for sql_type in [SQL_VARCHAR, SQL_WVARCHAR] {
                for c_type in [SQL_C_CHAR, SQL_C_WCHAR] {
                    assert!(
                        convert_char(c_type, sql_type, units, text).is_ok(),
                        "{c_type} -> {sql_type} rejected {text:?} at its own unit count"
                    );
                    assert_eq!(
                        convert_char(c_type, sql_type, units - 1, text).unwrap_err(),
                        ParamBuildError::StringTruncation,
                        "{c_type} -> {sql_type} accepted {text:?} one unit past the limit"
                    );
                }
            }
        }
    }

    /// Malformed narrow input is repaired lossily rather than reported. Pinned
    /// so a later switch to `22018` registers as a behaviour change (AB#47565).
    #[test]
    fn malformed_utf8_is_repaired_lossily() {
        let mut buf: Vec<u8> = vec![b'a', 0xFF, b'b'];
        let mut ind: SqlLen = buf.len() as SqlLen;
        let mut p = param(SQL_C_CHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_VARCHAR;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::VarcharMax(Some(s)) => assert_eq!(s.to_utf8_string(), "a\u{FFFD}b"),
            other => panic!("expected VarcharMax(Some), got {other:?}"),
        }
    }

    /// A surrogate pair costs two units, which is what `nvarchar(n)` counts.
    #[test]
    fn a_surrogate_pair_costs_two_units() {
        let emoji = "\u{1F600}";
        assert_eq!(
            convert_char(SQL_C_WCHAR, SQL_WVARCHAR, 1, emoji).unwrap_err(),
            ParamBuildError::StringTruncation
        );
        match convert_char(SQL_C_WCHAR, SQL_WVARCHAR, 2, emoji).unwrap() {
            SqlType::NVarchar(Some(s), 2) => assert_eq!(s.to_utf8_string(), emoji),
            other => panic!("expected NVarchar(Some, 2), got {other:?}"),
        }
    }

    /// A lone surrogate is counted before it is repaired, so the unit we measure
    /// is not always the unit that ships: a wide target passes it through, while
    /// a narrow one replaces it with U+FFFD - one UTF-16 unit in, three UTF-8
    /// bytes out. The wide-source mirror of `malformed_utf8_is_repaired_lossily`,
    /// and reachable from any application that binds one.
    ///
    /// The narrow half is also the collation gap in miniature: three UTF-8 bytes
    /// in a `varchar(1)`, which only fits once `serialize_string` folds them to a
    /// single-byte code page.
    #[test]
    fn a_lone_surrogate_is_measured_before_repair() {
        let mut units: Vec<u16> = vec![0xD800];
        let mut ind: SqlLen = std::mem::size_of_val(&units[..]) as SqlLen;

        let mut p = param(SQL_C_WCHAR, units.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_WVARCHAR;
        p.column_size = 1;
        match unsafe { bound_param_to_value(&p) }.unwrap().0 {
            SqlType::NVarchar(Some(s), 1) => {
                assert_eq!(s.as_utf16_bytes(), Some(&[0x00, 0xD8][..]))
            }
            other => panic!("expected NVarchar(Some, 1), got {other:?}"),
        }

        let mut p = param(SQL_C_WCHAR, units.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_VARCHAR;
        p.column_size = 1;
        match unsafe { bound_param_to_value(&p) }.unwrap().0 {
            SqlType::Varchar(Some(s), 1) => assert_eq!(s.to_utf8_string(), "\u{FFFD}"),
            other => panic!("expected Varchar(Some, 1), got {other:?}"),
        }
    }

    // --- Cross-family: integer C type -> character SQL type -------------------

    /// Binds `v` under `c_type` and converts it to `sql_type`/`column_size`.
    fn convert_int_to_char(
        c_type: SqlSmallInt,
        v: i64,
        sql_type: SqlSmallInt,
        column_size: usize,
    ) -> Result<SqlType, ParamBuildError> {
        let mut buf = v;
        let mut ind: SqlLen = 0;
        let mut p = int_param(
            c_type,
            sql_type,
            &mut buf as *mut i64 as *mut c_void,
            &mut ind,
        );
        p.column_size = column_size;
        unsafe { bound_param_to_value(&p) }.map(|(value, _)| value)
    }

    /// Base 10, no padding, and a sign only when negative - the shape
    /// `_ltoa_s`/`BigintToChar` produce in `ConvertToChar`.
    #[test]
    fn an_integer_is_formatted_base_ten_into_a_character_target() {
        let cases: &[(i64, &str)] = &[(0, "0"), (7, "7"), (-42, "-42"), (1234567890, "1234567890")];
        for (v, expected) in cases {
            match convert_int_to_char(SQL_C_SBIGINT, *v, SQL_VARCHAR, 32).unwrap() {
                SqlType::Varchar(Some(s), 32) => assert_eq!(&s.to_utf8_string(), expected),
                other => panic!("{v}: expected Varchar(Some, 32), got {other:?}"),
            }
        }
    }

    /// The formatted digits are transcoded like any other character source, so
    /// a wide target receives UTF-16.
    #[test]
    fn an_integer_reaches_a_wide_character_target_as_utf16() {
        match convert_int_to_char(SQL_C_SLONG, -1, SQL_WVARCHAR, 8).unwrap() {
            SqlType::NVarchar(Some(s), 8) => {
                assert_eq!(s.as_utf16_bytes(), Some(&[b'-', 0, b'1', 0][..]))
            }
            other => panic!("expected NVarchar(Some, 8), got {other:?}"),
        }
    }

    /// `ParameterType` names the wire type, so one integer buffer reaches every
    /// character declaration.
    #[test]
    fn an_integer_reaches_every_character_declaration() {
        let cases: &[(SqlSmallInt, SqlType)] = &[
            (SQL_CHAR, SqlType::Char(None, 4)),
            (SQL_VARCHAR, SqlType::Varchar(None, 4)),
            (SQL_LONGVARCHAR, SqlType::Text(None)),
            (SQL_WCHAR, SqlType::NChar(None, 4)),
            (SQL_WVARCHAR, SqlType::NVarchar(None, 4)),
            (SQL_WLONGVARCHAR, SqlType::NText(None)),
        ];
        for (sql_type, expected) in cases {
            let got = convert_int_to_char(SQL_C_SLONG, 12, *sql_type, 4).unwrap();
            assert_eq!(
                std::mem::discriminant(&got),
                std::mem::discriminant(expected),
                "{sql_type} produced {got:?}"
            );
        }
    }

    /// Digits are never blanks, so the trailing-blank exemption cannot absorb
    /// them: an over-long formatted value is `22001`, as msodbcsql reports after
    /// rewriting the inbound `01004` (`sqlcmisc.cpp:7429`).
    #[test]
    fn an_integer_too_wide_for_the_declared_length_is_22001() {
        assert_eq!(
            convert_int_to_char(SQL_C_SLONG, 12345, SQL_VARCHAR, 3),
            Err(ParamBuildError::StringTruncation)
        );
        // The sign counts against the length too.
        assert_eq!(
            convert_int_to_char(SQL_C_SLONG, -123, SQL_VARCHAR, 3),
            Err(ParamBuildError::StringTruncation)
        );
        assert!(convert_int_to_char(SQL_C_SLONG, 123, SQL_VARCHAR, 3).is_ok());
    }

    /// `SQL_C_UBIGINT` is widened unsigned, so a value past `i64::MAX` formats
    /// as itself rather than wrapping negative.
    #[test]
    fn an_unsigned_bigint_past_i64_max_formats_unsigned() {
        let mut buf = u64::MAX;
        let mut ind: SqlLen = 0;
        let mut p = int_param(
            SQL_C_UBIGINT,
            SQL_VARCHAR,
            &mut buf as *mut u64 as *mut c_void,
            &mut ind,
        );
        p.column_size = 32;
        match unsafe { bound_param_to_value(&p) }.unwrap().0 {
            SqlType::Varchar(Some(s), 32) => {
                assert_eq!(s.to_utf8_string(), "18446744073709551615")
            }
            other => panic!("expected Varchar(Some, 32), got {other:?}"),
        }
    }

    /// The tinyint sign rewrite is keyed on a `SQL_TINYINT` target, so a
    /// character target keeps `SQL_C_TINYINT` signed - the reading
    /// `ConvertToChar` uses when it loads the byte as `SCHAR`
    /// (`sqlccnvt.cpp:1673`).
    #[test]
    fn a_signed_tinyint_stays_signed_against_a_character_target() {
        let mut buf: i8 = -56;
        let mut ind: SqlLen = 0;
        let mut p = int_param(
            SQL_C_TINYINT,
            SQL_VARCHAR,
            &mut buf as *mut i8 as *mut c_void,
            &mut ind,
        );
        p.column_size = 8;
        match unsafe { bound_param_to_value(&p) }.unwrap().0 {
            SqlType::Varchar(Some(s), 8) => assert_eq!(s.to_utf8_string(), "-56"),
            other => panic!("expected Varchar(Some, 8), got {other:?}"),
        }
    }

    // --- Cross-family: character C type -> integer SQL type -------------------

    /// Exact integer literals round-trip through both character C types.
    #[test]
    fn an_integer_literal_reaches_an_integer_target() {
        for c_type in [SQL_C_CHAR, SQL_C_WCHAR] {
            let cases: &[(&str, SqlType)] = &[
                ("0", SqlType::Int(Some(0))),
                ("42", SqlType::Int(Some(42))),
                ("-42", SqlType::Int(Some(-42))),
                ("+42", SqlType::Int(Some(42))),
                // Blanks are padding on both ends (`sqlccnvt.cpp:7777`).
                ("   42   ", SqlType::Int(Some(42))),
            ];
            for (text, expected) in cases {
                assert_eq!(
                    convert_char(c_type, SQL_INTEGER, 0, text).unwrap(),
                    *expected,
                    "{c_type}: {text}"
                );
            }
        }
    }

    /// `ParameterType` names the wire type here too, and each target narrows
    /// independently.
    #[test]
    fn a_literal_reaches_every_integer_declaration() {
        let cases: &[(SqlSmallInt, SqlType)] = &[
            (SQL_TINYINT, SqlType::TinyInt(Some(12))),
            (SQL_SMALLINT, SqlType::SmallInt(Some(12))),
            (SQL_INTEGER, SqlType::Int(Some(12))),
            (SQL_BIGINT, SqlType::BigInt(Some(12))),
        ];
        for (sql_type, expected) in cases {
            assert_eq!(
                convert_char(SQL_C_CHAR, *sql_type, 0, "12").unwrap(),
                *expected
            );
        }
    }

    /// A dropped fraction is an *error* inbound, not the `01S07` warning the
    /// fetch direction reports: `ParamToSQLType` rewrites it to `IDS_22_001` for
    /// any non-2.x application (`sqlcfunc.cpp:3348`).
    #[test]
    fn a_dropped_fraction_is_22001_not_a_warning() {
        for text in ["12.7", "-0.5", "0.001"] {
            assert_eq!(
                convert_char(SQL_C_CHAR, SQL_INTEGER, 0, text),
                Err(ParamBuildError::StringTruncation),
                "{text}"
            );
        }
    }

    /// Only a *non-zero* dropped digit is truncation. msodbcsql flags the same
    /// way - `if (c != '0') Error = CVT_FRACT_TRUNC` (`sqlccnvt.cpp:7823`) - so
    /// a fraction that loses nothing converts cleanly.
    #[test]
    fn a_zero_fraction_loses_nothing_and_converts() {
        for text in ["12.", "12.0", "12.000", "-12.0"] {
            let expected = if text.starts_with('-') { -12 } else { 12 };
            assert_eq!(
                convert_char(SQL_C_CHAR, SQL_INTEGER, 0, text).unwrap(),
                SqlType::Int(Some(expected)),
                "{text}"
            );
        }
    }

    /// Narrowing runs before the fraction rewrite can fire, so `22003` wins when
    /// a value both overflows the target and carries a fraction.
    #[test]
    fn overflow_outranks_a_dropped_fraction() {
        assert_eq!(
            convert_char(SQL_C_CHAR, SQL_TINYINT, 0, "999.5"),
            Err(ParamBuildError::Value(ConvError::OutOfRange))
        );
    }

    /// A magnitude the target cannot hold is `22003`, including a negative into
    /// the one unsigned SQL integer.
    #[test]
    fn a_literal_outside_the_target_range_is_22003() {
        let cases: &[(SqlSmallInt, &str)] = &[
            (SQL_TINYINT, "256"),
            (SQL_TINYINT, "-1"),
            (SQL_SMALLINT, "32768"),
            (SQL_INTEGER, "2147483648"),
            (SQL_BIGINT, "9223372036854775808"),
            // Well-formed but past `i128`, so an overflow rather than a syntax
            // error (`sqlccnvt.cpp:7840` vs `:7809`).
            (SQL_BIGINT, "9999999999999999999999999999999999999999999"),
        ];
        for (sql_type, text) in cases {
            assert_eq!(
                convert_char(SQL_C_CHAR, *sql_type, 0, text),
                Err(ParamBuildError::Value(ConvError::OutOfRange)),
                "{sql_type}: {text}"
            );
        }
    }

    /// Anything that is not a numeric literal is `22018`. Only blanks are
    /// padding, so other whitespace and interior blanks are invalid too.
    #[test]
    fn a_non_numeric_literal_is_22018() {
        for text in [
            "abc", "", "   ", "1 2", "\t12", "12\n", "--1", "1.2.3", "0x1F", "NaN", "inf", "1e",
            "12abc", ".",
        ] {
            assert_eq!(
                convert_char(SQL_C_CHAR, SQL_INTEGER, 0, text),
                Err(ParamBuildError::Value(ConvError::InvalidCharacterValue)),
                "{text:?}"
            );
        }
    }

    /// Scientific notation is accepted, matching msodbcsql's split to
    /// `CharToDouble` once it spots an `e`/`E` (`sqlccnvt.cpp:5088`).
    #[test]
    fn scientific_notation_is_accepted() {
        assert_eq!(
            convert_char(SQL_C_CHAR, SQL_INTEGER, 0, "1e3").unwrap(),
            SqlType::Int(Some(1000))
        );
        assert_eq!(
            convert_char(SQL_C_CHAR, SQL_INTEGER, 0, "-1.5E2").unwrap(),
            SqlType::Int(Some(-150))
        );
        for c_type in [SQL_C_CHAR, SQL_C_WCHAR] {
            assert_eq!(
                convert_char(c_type, SQL_BIGINT, 0, "1e400"),
                Err(ParamBuildError::Value(ConvError::OutOfRange))
            );
            for text in ["1e-999", "-1e-999"] {
                let expected = if cfg!(windows) {
                    Ok(SqlType::BigInt(Some(0)))
                } else {
                    Err(ParamBuildError::Value(ConvError::OutOfRange))
                };
                assert_eq!(convert_char(c_type, SQL_BIGINT, 0, text), expected);
            }
            assert_eq!(
                convert_char(c_type, SQL_BIGINT, 0, "0e-999").unwrap(),
                SqlType::BigInt(Some(0))
            );
        }
    }

    /// The wide arm decodes UTF-16 rather than narrowing through the ANSI code
    /// page as msodbcsql does, which agrees on every string that parses.
    #[test]
    fn a_wide_literal_parses_through_utf16() {
        assert_eq!(
            convert_char(SQL_C_WCHAR, SQL_BIGINT, 0, "-9223372036854775808").unwrap(),
            SqlType::BigInt(Some(i64::MIN))
        );
        assert_eq!(
            convert_char(SQL_C_WCHAR, SQL_INTEGER, 0, "١٢"),
            Err(ParamBuildError::Value(ConvError::InvalidCharacterValue))
        );
    }

    /// `ColumnSize` describes a character declaration, so it has no say over an
    /// integer target - the value is bounded by the target's range instead.
    #[test]
    fn column_size_does_not_bound_an_integer_target() {
        assert_eq!(
            convert_char(SQL_C_CHAR, SQL_INTEGER, 1, "1234567").unwrap(),
            SqlType::Int(Some(1234567))
        );
    }

    /// The parse is locale-independent in both drivers. msodbcsql keeps an
    /// entire NLS suite for numeric parameters
    /// (`testsrc/.../ODBCNLS/src/TCSQLBindParamNonChar.cpp`), which still binds
    /// the *invariant* spelling: `CharToBigint` accepts ASCII digits and a
    /// leading sign only, so a grouped or comma-decimal literal is `CVT_ERROR`
    /// however the thread locale is set.
    #[test]
    fn locale_formatted_numbers_are_rejected() {
        for text in ["1,234", "1,5", "1 234", "1.234,5", "\u{a0}12"] {
            assert_eq!(
                convert_char(SQL_C_CHAR, SQL_INTEGER, 0, text),
                Err(ParamBuildError::Value(ConvError::InvalidCharacterValue)),
                "{text:?}"
            );
        }
    }

    /// A numeric literal reaches the parser through the same indicator rules as
    /// any other character buffer, `SQL_NTS` included - which is how an
    /// application most often binds one.
    #[test]
    fn an_nts_literal_reaches_an_integer_target() {
        let mut buf: Vec<u8> = b"-42\0".to_vec();
        let mut ind: SqlLen = SQL_NTS as SqlLen;
        let mut p = param(SQL_C_CHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_INTEGER;
        assert_eq!(
            unsafe { bound_param_to_value(&p) }.unwrap().0,
            SqlType::Int(Some(-42))
        );

        // An explicit length that counts the terminator still parses:
        // `CharToBigint` loops `while (len < srclen && charstr[len] != '\0')`
        // (`sqlccnvt.cpp:7800`), so the NUL ends the number rather than
        // invalidating it. Passing `strlen + 1` is a common enough application
        // slip to be worth matching.
        let mut ind: SqlLen = 4;
        let mut p = param(SQL_C_CHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_INTEGER;
        assert_eq!(
            unsafe { bound_param_to_value(&p) }.unwrap().0,
            SqlType::Int(Some(-42))
        );
    }

    /// A leading NUL leaves no number. msodbcsql's `CharToBigint` loop exits
    /// immediately and yields 0 with `CVT_NO_ERROR`; this rejects instead, which
    /// is the same answer msodbcsql gives for the identical buffer under
    /// `SQL_NTS`. Pinned because it is the one NUL position where the two differ.
    #[test]
    fn a_leading_nul_is_not_a_number() {
        let mut buf: Vec<u8> = vec![0, b'1', b'2'];
        let mut ind: SqlLen = 3;
        let mut p = param(SQL_C_CHAR, buf.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_INTEGER;
        assert_eq!(
            unsafe { bound_param_to_value(&p) },
            Err(ParamBuildError::Value(ConvError::InvalidCharacterValue))
        );
    }

    /// An unbounded `ColumnSize` selects `varchar(max)` for a formatted integer
    /// exactly as it does for a character source, so the digits are never
    /// length-checked.
    #[test]
    fn an_integer_reaches_the_max_types_when_column_size_is_unbounded() {
        match convert_int_to_char(SQL_C_SLONG, 12345, SQL_VARCHAR, 0).unwrap() {
            SqlType::VarcharMax(Some(s)) => assert_eq!(s.to_utf8_string(), "12345"),
            other => panic!("expected VarcharMax(Some), got {other:?}"),
        }
        match convert_int_to_char(SQL_C_SLONG, 12345, SQL_WVARCHAR, 0).unwrap() {
            SqlType::NVarcharMax(Some(_)) => {}
            other => panic!("expected NVarcharMax(Some), got {other:?}"),
        }
    }

    /// A fraction is reported however long the literal. `parse_decimal_literal`
    /// gives up past an exact `i128` mantissa, and routing that to `f64` would
    /// round the fraction away silently - `CharToBigint` flags any non-zero
    /// digit past the scale regardless of length (`sqlccnvt.cpp:7823`).
    #[test]
    fn a_fraction_past_the_exact_mantissa_is_still_22001() {
        let wide = format!("1.{}1", "0".repeat(42));
        assert_eq!(
            convert_char(SQL_C_CHAR, SQL_INTEGER, 0, &wide),
            Err(ParamBuildError::StringTruncation),
            "{wide}"
        );

        // All-zero past the mantissa drops nothing, so it still converts.
        let zeros = format!("7.{}", "0".repeat(42));
        assert_eq!(
            convert_char(SQL_C_CHAR, SQL_INTEGER, 0, &zeros).unwrap(),
            SqlType::Int(Some(7))
        );

        // An integer part too wide for any target stays `22003`, matching
        // `CVT_PREC` from the accumulator.
        let huge = format!("{}.5", "9".repeat(41));
        assert_eq!(
            convert_char(SQL_C_CHAR, SQL_BIGINT, 0, &huge),
            Err(ParamBuildError::Value(ConvError::OutOfRange))
        );
    }

    /// Only the `max` types are unbounded. `text`/`ntext` have no declared
    /// length but are still bounded by `ColumnSize`, as msodbcsql bounds them
    /// (`sqlcfunc.cpp:2898`).
    #[test]
    fn only_the_max_types_are_unbounded() {
        use crate::api::type_rules::parameter_column_size_is_valid;

        let long = "x".repeat(9000);
        for (c_type, sql_type) in [(SQL_C_CHAR, SQL_VARCHAR), (SQL_C_WCHAR, SQL_WVARCHAR)] {
            assert!(
                convert_char(c_type, sql_type, 0, &long).is_ok(),
                "{c_type} -> {sql_type} truncated a max target"
            );
        }
        for (c_type, sql_type) in [
            (SQL_C_CHAR, SQL_LONGVARCHAR),
            (SQL_C_CHAR, SQL_WLONGVARCHAR),
            (SQL_C_WCHAR, SQL_LONGVARCHAR),
            (SQL_C_WCHAR, SQL_WLONGVARCHAR),
        ] {
            assert!(convert_char(c_type, sql_type, 9000, &long).is_ok());
            assert_eq!(
                convert_char(c_type, sql_type, 3, "abcd").unwrap_err(),
                ParamBuildError::StringTruncation,
                "{c_type} -> {sql_type} ignored ColumnSize"
            );
        }

        // 0 is not the `max` spelling for these: it sets the bound to zero and
        // rejects every non-empty value, so the bind gate refuses it with HY104
        // first - as msodbcsql's `CheckSqlPrec` does (`sqlcdesc.cpp:11805`).
        for sql_type in [SQL_LONGVARCHAR, SQL_WLONGVARCHAR] {
            assert!(!parameter_column_size_is_valid(sql_type, 0));
            assert_eq!(
                convert_char(SQL_C_CHAR, sql_type, 0, "a").unwrap_err(),
                ParamBuildError::StringTruncation,
                "sql_type {sql_type}"
            );
        }
    }

    /// `sql_family` and the bind-time matrix hold the same type knowledge in two
    /// places, so pin them together. The matrix no longer partitions by family -
    /// a character buffer reaches the integer types and an integer buffer the
    /// character ones - so what it can still settle is *reachability*: a
    /// `sql_type` has a family exactly when some C type can reach it. The family
    /// assignment itself is pinned by the explicit lists that follow.
    #[test]
    fn sql_family_agrees_with_the_conversion_matrix() {
        // One C type per matrix row, so "reachable" means reachable by anything.
        let probes = [
            SQL_C_CHAR,
            SQL_C_WCHAR,
            SQL_C_SLONG,
            SQL_C_BINARY,
            SQL_C_BIT,
            SQL_C_FLOAT,
            SQL_C_DOUBLE,
            SQL_C_GUID,
            SQL_C_TYPE_DATE,
            SQL_C_TYPE_TIME,
            SQL_C_TYPE_TIMESTAMP,
            SQL_C_SS_TIME2,
            SQL_C_SS_TIMESTAMPOFFSET,
        ];
        for sql_type in -160..=120 {
            let reachable = probes
                .iter()
                .any(|c_type| is_supported_conversion(*c_type, sql_type));
            assert_eq!(
                sql_family(sql_type).is_some(),
                reachable,
                "sql_type {sql_type}"
            );
        }

        let families: &[(SqlFamily, &[SqlSmallInt])] = &[
            (
                SqlFamily::Character,
                &[
                    SQL_CHAR,
                    SQL_VARCHAR,
                    SQL_LONGVARCHAR,
                    SQL_WCHAR,
                    SQL_WVARCHAR,
                    SQL_WLONGVARCHAR,
                ],
            ),
            (
                SqlFamily::Integer,
                &[SQL_TINYINT, SQL_SMALLINT, SQL_INTEGER, SQL_BIGINT],
            ),
            (
                SqlFamily::Binary,
                &[SQL_BINARY, SQL_VARBINARY, SQL_LONGVARBINARY],
            ),
            (SqlFamily::Bit, &[SQL_BIT]),
            (SqlFamily::Float, &[SQL_REAL, SQL_FLOAT, SQL_DOUBLE]),
            (SqlFamily::Decimal, &[SQL_DECIMAL, SQL_NUMERIC]),
            (SqlFamily::Guid, &[SQL_GUID]),
            (
                SqlFamily::DateTime,
                &[
                    SQL_TYPE_DATE,
                    SQL_TYPE_TIME,
                    SQL_TYPE_TIMESTAMP,
                    SQL_SS_TIME2,
                    SQL_SS_TIMESTAMPOFFSET,
                ],
            ),
            (SqlFamily::Xml, &[SQL_SS_XML]),
            (SqlFamily::Variant, &[SQL_SS_VARIANT]),
        ];
        for (family, sql_types) in families {
            for sql_type in *sql_types {
                assert_eq!(sql_family(*sql_type), Some(*family), "sql_type {sql_type}");
            }
        }
    }

    #[test]
    fn null_indicator_yields_typed_null() {
        let mut ind: SqlLen = SQL_NULL_DATA;
        let mut p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_VARCHAR;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        assert!(matches!(value, SqlType::VarcharMax(None)));
    }

    #[test]
    fn output_only_does_not_read_uninitialized_buffers() {
        use crate::api::odbc_types::{SQL_PARAM_OUTPUT, SQL_RETURN_VALUE};
        for direction in [SQL_PARAM_OUTPUT, SQL_RETURN_VALUE] {
            let mut value = std::mem::MaybeUninit::<[u8; 8]>::uninit();
            let mut indicator = std::mem::MaybeUninit::<SqlLen>::uninit();
            let mut p = param(
                SQL_C_CHAR,
                value.as_mut_ptr().cast(),
                indicator.as_mut_ptr(),
            );
            p.input_output_type = direction;
            p.sql_type = SQL_VARCHAR;
            p.column_size = 8;
            p.buffer_length = 8;
            assert!(unsafe { data_at_exec_indicator(&p) }.is_none());
            let (rpc, outcome) =
                unsafe { bound_param_to_rpc(Some("@P1".into()), &p, None, false) }.unwrap();
            assert!(
                mssql_tds::test_client_support::rpc_parameter_status(&rpc)
                    .contains(StatusFlags::BY_REF_VALUE)
            );
            assert_eq!(outcome, ConvOk::Exact);
            assert!(matches!(
                unsafe { bound_param_to_value(&p) }.unwrap().0,
                SqlType::Varchar(None, 8)
            ));
        }
    }

    #[test]
    fn rpc_parameter_direction_sets_only_the_output_flag() {
        use crate::api::odbc_types::{
            SQL_PARAM_INPUT, SQL_PARAM_INPUT_OUTPUT, SQL_PARAM_OUTPUT, SQL_RETURN_VALUE,
        };
        use mssql_tds::test_client_support::rpc_parameter_status;

        for (direction, expected) in [
            (SQL_PARAM_INPUT, StatusFlags::NONE),
            (SQL_PARAM_INPUT_OUTPUT, StatusFlags::BY_REF_VALUE),
            (SQL_PARAM_OUTPUT, StatusFlags::BY_REF_VALUE),
            (SQL_RETURN_VALUE, StatusFlags::BY_REF_VALUE),
        ] {
            for name in [None, Some("@P1".to_string())] {
                let mut value = *b"42";
                let mut length = 2;
                let mut p = param(SQL_C_CHAR, value.as_mut_ptr().cast(), &mut length);
                p.input_output_type = direction;
                p.sql_type = SQL_INTEGER;
                let (rpc, _) = unsafe { bound_param_to_rpc(name, &p, None, false) }.unwrap();
                assert_eq!(
                    rpc_parameter_status(&rpc).bits(),
                    expected.bits(),
                    "{direction}"
                );
            }
        }
    }

    #[test]
    fn output_only_ignores_length_contents_and_retains_null_metadata() {
        use crate::api::odbc_types::SQL_PARAM_OUTPUT;
        for length in [SQL_NTS as SqlLen, SQL_DATA_AT_EXEC, SQL_NO_TOTAL, 99] {
            let mut indicator = length;
            let mut p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut indicator);
            p.input_output_type = SQL_PARAM_OUTPUT;
            p.sql_type = SQL_DECIMAL;
            p.column_size = 12;
            p.decimal_digits = 3;
            assert!(unsafe { data_at_exec_indicator(&p) }.is_none());
            let ((value, metadata), outcome) =
                unsafe { bound_param_to_value_with_outcome(&p, None) }.unwrap();
            assert!(matches!(value, SqlType::Decimal(None)));
            assert_eq!(metadata.unwrap().precision, Some(12));
            assert_eq!(metadata.unwrap().scale, Some(3));
            assert_eq!(outcome, ConvOk::Exact);
        }
        let mut p = param(SQL_C_CHAR, std::ptr::null_mut(), std::ptr::null_mut());
        p.input_output_type = SQL_PARAM_OUTPUT;
        p.sql_type = SQL_VARCHAR;
        assert!(matches!(
            unsafe { bound_param_to_value(&p) }.unwrap().0,
            SqlType::VarcharMax(None)
        ));
    }

    #[test]
    fn unsupported_c_type_is_rejected() {
        let mut ind: SqlLen = 4;
        let mut val: [u8; 8] = [0; 8];
        let p = param(12345, val.as_mut_ptr() as *mut c_void, &mut ind);
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::UnsupportedCType(12345));
    }

    #[test]
    fn data_at_exec_is_rejected() {
        let mut ind: SqlLen = SQL_DATA_AT_EXEC;
        let p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::DataAtExecNotStaged);
    }

    /// `SQL_LEN_DATA_AT_EXEC(n)` encodes as a large negative indicator, which
    /// would otherwise be caught by the invalid-length check below it and
    /// misreported as a bad buffer length.
    #[test]
    fn data_at_exec_with_declared_length_is_rejected() {
        let mut ind: SqlLen = SQL_LEN_DATA_AT_EXEC_OFFSET - 16;
        let p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::DataAtExecNotStaged);
    }

    #[test]
    fn invalid_indicator_is_rejected() {
        let mut ind: SqlLen = SQL_NO_TOTAL;
        let p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::InvalidLength(SQL_NO_TOTAL));
    }

    /// `SQL_DEFAULT_PARAM` is only legal for a canonical procedure call, which
    /// this driver does not support, so it is 07S01 rather than "not yet
    /// implemented" (msodbcsql `sqlccmd.cpp` -> IDS_07_S01).
    #[test]
    fn default_param_indicator_is_invalid_use_not_unimplemented() {
        let mut ind: SqlLen = SQL_DEFAULT_PARAM;
        let p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::InvalidUseOfDefaultParam);
        assert_eq!(err.diag().state, *b"07S01");
    }

    #[test]
    fn null_indicator_wchar_yields_typed_null() {
        let mut ind: SqlLen = SQL_NULL_DATA;
        let mut p = param(SQL_C_WCHAR, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_WVARCHAR;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        assert!(matches!(value, SqlType::NVarcharMax(None)));
    }

    /// A UDT binding with no `SQL_CA_SS_UDT_TYPE_NAME` cannot be declared: the
    /// server resolves the type from the name, so there is nothing to send.
    /// msodbcsql refuses the same binding before execute.
    #[test]
    fn a_udt_without_a_type_name_is_rejected() {
        let mut ind: SqlLen = SQL_NULL_DATA;
        let mut p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_SS_UDT;
        let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
        assert_eq!(err, ParamBuildError::MissingUdtTypeName);
    }

    fn udt_binding(type_name: &str, catalog: &str, schema: &str) -> Option<Box<UdtNames>> {
        Some(Box::new(UdtNames {
            catalog: catalog.to_string(),
            schema: schema.to_string(),
            type_name: type_name.to_string(),
            tvp_type_name: String::new(),
            assembly_type_name: String::new(),
        }))
    }

    /// The payload reaches the wire untouched: a UDT's bytes are its own
    /// serialized form, so there is nothing to convert, only to name.
    #[test]
    fn a_udt_passes_its_payload_through_unchanged() {
        let mut bytes = vec![0x01u8, 0x02, 0xFE];
        let mut ind: SqlLen = 3;
        let mut p = param(SQL_C_BINARY, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_UDT;
        let names = udt_binding("hierarchyid", "", "");

        let (value, _) = unsafe { bound_param_to_value_named(&p, names.as_deref()) }.unwrap();
        match value {
            SqlType::Udt(name, Some(payload)) => {
                assert_eq!(payload, vec![0x01, 0x02, 0xFE]);
                assert_eq!(name.type_name, "hierarchyid");
                assert_eq!(name.db_name, None);
                assert_eq!(name.schema_name, None);
            }
            other => panic!("expected a UDT, got {other:?}"),
        }
    }

    /// A character buffer does not reach a UDT: msodbcsql hex-decodes one,
    /// two characters to the byte, rather than passing it through, so
    /// admitting the row while sending the buffer verbatim would put different
    /// bytes on the wire for the same binding. Refused past the bind gate the
    /// same way, via the `_ =>` unsupported-conversion arm.
    ///
    /// Source reading only - see the citation chain on the `SqlFamily::Udt`
    /// arm in `bound_param_to_value`. A measured retail run may turn this into
    /// an implemented decode (AB#48815).
    #[test]
    fn a_character_buffer_does_not_reach_a_udt() {
        for c_type in [SQL_C_WCHAR, SQL_C_CHAR] {
            // UTF-16LE 'A' - even length so a wide read would be well-formed.
            let mut bytes = vec![0x41u8, 0x00];
            let mut ind: SqlLen = 2;
            let mut p = param(c_type, bytes.as_mut_ptr() as *mut c_void, &mut ind);
            p.sql_type = SQL_SS_UDT;
            let names = udt_binding("hierarchyid", "", "");

            let err = unsafe { bound_param_to_value_named(&p, names.as_deref()) }.unwrap_err();
            assert_eq!(err, ParamBuildError::ConversionNotImplemented, "{c_type}");
        }
    }

    /// Catalog and schema are optional and only sent when the application set
    /// them; an empty part is absent rather than an empty name.
    #[test]
    fn a_udt_carries_the_qualification_the_application_supplied() {
        let mut bytes = vec![0u8];
        let mut ind: SqlLen = 1;
        let mut p = param(SQL_C_BINARY, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_UDT;
        let names = udt_binding("Point", "mydb", "dbo");

        let (value, _) = unsafe { bound_param_to_value_named(&p, names.as_deref()) }.unwrap();
        match value {
            SqlType::Udt(name, _) => {
                assert_eq!(name.db_name.as_deref(), Some("mydb"));
                assert_eq!(name.schema_name.as_deref(), Some("dbo"));
                assert_eq!(name.type_name, "Point");
            }
            other => panic!("expected a UDT, got {other:?}"),
        }
    }

    /// A NULL UDT still declares its type: the header carries the name whether
    /// or not there is a payload.
    #[test]
    fn a_null_udt_still_names_its_type() {
        let mut ind: SqlLen = SQL_NULL_DATA;
        let mut p = param(SQL_C_BINARY, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_SS_UDT;
        let names = udt_binding("hierarchyid", "", "");

        let (value, _) = unsafe { bound_param_to_value_named(&p, names.as_deref()) }.unwrap();
        match value {
            SqlType::Udt(name, None) => assert_eq!(name.type_name, "hierarchyid"),
            other => panic!("expected a NULL UDT, got {other:?}"),
        }
    }

    /// A UDT streams through data-at-execution with its identity in `TYPE_INFO`.
    #[test]
    fn a_udt_supplied_at_execution_keeps_its_name() {
        let names = udt_binding("hierarchyid", "", "dbo");

        match dae_plan(SQL_C_BINARY, SQL_SS_UDT, names.as_deref()).unwrap() {
            DaePlan::Stream(StreamedSqlType::Udt(name)) => {
                assert_eq!(name.type_name, "hierarchyid");
                assert_eq!(name.schema_name.as_deref(), Some("dbo"));
            }
            other => panic!("expected a streamed UDT, got {other:?}"),
        }
    }

    #[test]
    fn a_streamed_udt_requires_its_type_name() {
        assert_eq!(
            dae_plan(SQL_C_BINARY, SQL_SS_UDT, None),
            Err(ParamBuildError::MissingUdtTypeName)
        );
    }

    /// A bounded `ColumnSize` bounds the payload: msodbcsql raises `22001`
    /// when `cbData > min(cbColDef, SQL_PREC_UDT)` (`sqlcfunc.cpp:2681-2696`).
    ///
    /// The zero-overflow case is asserted too, and it is the one that is easy
    /// to get wrong: the `varbinary` arm immediately above in the reference
    /// trims a zero-only overflow via `CheckTrailingZeros`
    /// (`sqlcfunc.cpp:2606-2616`), which is what `trim_zero_overflow` mirrors
    /// here - but the UDT arm has no such call, so a zero-padded payload past
    /// the declaration is refused rather than trimmed.
    #[test]
    fn a_udt_payload_past_a_bounded_column_size_is_refused() {
        let names = udt_binding("hierarchyid", "", "");
        for (payload, column_size, expected) in [
            // Exactly at the declaration, and under it: both fit.
            (vec![1u8, 2, 3], 3usize, true),
            (vec![1u8, 2], 3, true),
            // One byte past a bounded declaration.
            (vec![1u8, 2, 3, 4], 3, false),
            // Past it, but the overflow is zeros - trimmed for `varbinary`,
            // refused for a UDT.
            (vec![1u8, 2, 3, 0], 3, false),
            // `SQL_SS_LENGTH_UNLIMITED`: no ceiling is applied at all.
            (vec![1u8, 2, 3, 4], 0, true),
            // Past `SQL_PREC_UDT` even though the declaration says otherwise.
            // `SQLBindParameter` caps `ColumnSize` at 8000, but that is not the
            // only way into `ipd.length`: `SQL_DESC_LENGTH` is writable on an
            // IPD (`classify_field`) and `set_desc_field` stores it without
            // consulting `parameter_column_size_is_valid`. The `min` is what
            // keeps that route matching `min(cbColDef, SQL_PREC_UDT)`.
            (vec![7u8; 9000], 20_000, false),
        ] {
            let mut bytes = payload.clone();
            let mut ind: SqlLen = bytes.len() as SqlLen;
            let mut p = param(SQL_C_BINARY, bytes.as_mut_ptr().cast(), &mut ind);
            p.sql_type = SQL_SS_UDT;
            p.column_size = column_size;
            let result = unsafe { bound_param_to_value_named(&p, names.as_deref()) };
            if expected {
                assert!(
                    result.is_ok(),
                    "payload {payload:?} with ColumnSize {column_size} should bind"
                );
            } else {
                assert_eq!(
                    result.unwrap_err(),
                    ParamBuildError::StringTruncation,
                    "payload {payload:?} with ColumnSize {column_size}"
                );
            }
        }
    }

    /// Each parameter carries its own identity: msodbcsql sets
    /// `SQL_CA_SS_UDT_TYPE_NAME` per IPD record, so two UDT parameters in one
    /// statement must not share a name.
    #[test]
    fn each_udt_parameter_carries_its_own_type_name() {
        let mut first_bytes = vec![1u8];
        let mut second_bytes = vec![2u8];
        let mut first_ind: SqlLen = 1;
        let mut second_ind: SqlLen = 1;

        let mut first = param(
            SQL_C_BINARY,
            first_bytes.as_mut_ptr() as *mut c_void,
            &mut first_ind,
        );
        first.sql_type = SQL_SS_UDT;
        let first_names = udt_binding("hierarchyid", "", "");

        let mut second = param(
            SQL_C_BINARY,
            second_bytes.as_mut_ptr() as *mut c_void,
            &mut second_ind,
        );
        second.sql_type = SQL_SS_UDT;
        let second_names = udt_binding("Point", "mydb", "dbo");

        let (first_value, _) =
            unsafe { bound_param_to_value_named(&first, first_names.as_deref()) }.unwrap();
        let (second_value, _) =
            unsafe { bound_param_to_value_named(&second, second_names.as_deref()) }.unwrap();
        match (first_value, second_value) {
            (SqlType::Udt(a, _), SqlType::Udt(b, _)) => {
                assert_eq!(a.type_name, "hierarchyid");
                assert_eq!(a.db_name, None);
                assert_eq!(b.type_name, "Point");
                assert_eq!(b.db_name.as_deref(), Some("mydb"));
            }
            other => panic!("expected two UDTs, got {other:?}"),
        }
    }

    /// A zero-length payload is a legal UDT value and distinct from NULL: the
    /// header declares a present value of length zero.
    #[test]
    fn an_empty_udt_payload_is_not_null() {
        let mut bytes = vec![0u8];
        let mut ind: SqlLen = 0;
        let mut p = param(SQL_C_BINARY, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_UDT;
        let names = udt_binding("hierarchyid", "", "");

        let (value, _) = unsafe { bound_param_to_value_named(&p, names.as_deref()) }.unwrap();
        match value {
            SqlType::Udt(_, Some(payload)) => assert!(payload.is_empty()),
            other => panic!("expected an empty UDT payload, got {other:?}"),
        }
    }

    /// msodbcsql binds a binary variant with an explicit `ColumnSize` - 16 for
    /// a `SQL_SS_TIME2_STRUCT` in its own datetime suite - so the declared
    /// inner length follows `ColumnSize` when the application states one,
    /// rather than always landing on the ceiling.
    #[test]
    fn a_binary_variant_honours_an_explicit_column_size() {
        let mut bytes = vec![0xABu8; 12];
        let mut ind: SqlLen = 12;
        let mut p = param(SQL_C_BINARY, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_VARIANT;
        p.column_size = 16;

        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::Variant(inner) => assert!(
                matches!(*inner, SqlType::VarBinary(Some(ref b), 16) if b.len() == 12),
                "got {inner:?}"
            ),
            other => panic!("expected a Variant, got {other:?}"),
        }
    }

    /// A zero-length binary variant is a present value, not NULL, and still
    /// declares a usable inner length.
    #[test]
    fn an_empty_binary_variant_is_not_null() {
        let mut bytes = vec![0u8];
        let mut ind: SqlLen = 0;
        let mut p = param(SQL_C_BINARY, bytes.as_mut_ptr() as *mut c_void, &mut ind);
        p.sql_type = SQL_SS_VARIANT;

        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::Variant(inner) => assert!(
                matches!(*inner, SqlType::VarBinary(Some(ref b), _) if b.is_empty()),
                "got {inner:?}"
            ),
            other => panic!("expected a Variant, got {other:?}"),
        }
    }

    /// A NULL is still declared with its SQL type, so a fixed-length one needs a
    /// real length: `char(0)` is not legal T-SQL. `SQLBindParameter` rejects the
    /// `ColumnSize` before this point, so reaching here means the two checks
    /// disagree.
    #[test]
    fn explicit_char_null_with_zero_column_size_is_rejected() {
        for (c_type, sql_type) in [(SQL_C_CHAR, SQL_CHAR), (SQL_C_WCHAR, SQL_WCHAR)] {
            let mut ind: SqlLen = SQL_NULL_DATA;
            let mut p = param(c_type, std::ptr::null_mut(), &mut ind);
            p.sql_type = sql_type;
            let err = unsafe { bound_param_to_value(&p) }.unwrap_err();
            assert_eq!(
                err,
                ParamBuildError::InvalidParameterSize(0),
                "sql_type {sql_type}"
            );
            assert_eq!(err.diag().state, *b"HY104");
        }
    }

    /// The variable-length types read the same 0 as the `max` spelling.
    #[test]
    fn explicit_varchar_null_with_zero_column_size_is_max() {
        let mut ind: SqlLen = SQL_NULL_DATA;
        let mut p = param(SQL_C_CHAR, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_VARCHAR;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        assert!(matches!(value, SqlType::VarcharMax(None)));

        let mut p = param(SQL_C_WCHAR, std::ptr::null_mut(), &mut ind);
        p.sql_type = SQL_WVARCHAR;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        assert!(matches!(value, SqlType::NVarcharMax(None)));
    }

    /// `SQLBindParameter` screens `ColumnSize` with `parameter_column_size_is_valid`
    /// and the declaration is built here from the same value, so the two encode
    /// the same limits in two places. Anything the bind gate accepts must be
    /// declarable, or the application gets `HY104` from a call it was told had
    /// succeeded.
    ///
    /// Only that direction is asserted. The declaration is deliberately laxer:
    /// an oversized variable-length `ColumnSize` widens to `max` here
    /// (`variable_length`), which the bind gate rejects first, matching
    /// msodbcsql's `CheckSqlPrec`.
    #[test]
    fn every_bind_accepted_column_size_is_declarable() {
        use crate::api::type_rules::parameter_column_size_is_valid;

        for sql_type in [
            SQL_CHAR,
            SQL_WCHAR,
            SQL_BINARY,
            SQL_VARCHAR,
            SQL_WVARCHAR,
            SQL_VARBINARY,
            SQL_LONGVARCHAR,
            SQL_WLONGVARCHAR,
            SQL_LONGVARBINARY,
            SQL_SS_XML,
            SQL_DECIMAL,
            SQL_NUMERIC,
        ] {
            for column_size in [0, 1, 37, 38, 39, 4000, 4001, 8000, 8001] {
                if !parameter_column_size_is_valid(sql_type, column_size) {
                    continue;
                }
                assert!(
                    typed_null(sql_type, column_size, 0, None).is_ok(),
                    "sql_type {sql_type}: bind accepts ColumnSize {column_size} \
                     but the declaration cannot be built"
                );
            }
        }
    }

    #[test]
    fn default_null_uses_described_sql_type() {
        let mut ind: SqlLen = SQL_NULL_DATA;
        let mut p = default_param(SQL_INTEGER, &mut ind);
        p.column_size = 10;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        assert!(matches!(value, SqlType::Int(None)));

        p.sql_type = SQL_WVARCHAR;
        p.column_size = 40;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        assert!(matches!(value, SqlType::NVarchar(None, 40)));
    }

    /// A defaulted bind of a character SQL type really can describe its buffer
    /// with a character C type, so it reads normally.
    ///
    /// The converse - `decimal`, `numeric`, `sql_variant` and `xml` borrowing
    /// `SQL_C_CHAR`/`SQL_C_WCHAR` and being read as text - is now rejected at
    /// bind by the conversion matrix, and is covered by
    /// `default_bind_rejects_sql_types_whose_default_c_type_is_character`.
    #[test]
    fn default_non_null_reads_character_sql_types() {
        let mut buf: Vec<u8> = b"hello\0".to_vec();
        let mut ind: SqlLen = SQL_NTS as SqlLen;
        let mut p = default_param(SQL_VARCHAR, &mut ind);
        p.parameter_value_ptr = buf.as_mut_ptr() as *mut c_void;
        let (value, _) = unsafe { bound_param_to_value(&p) }.unwrap();
        match value {
            SqlType::VarcharMax(Some(s)) => assert_eq!(s.to_utf8_string(), "hello"),
            other => panic!("expected VarcharMax(Some), got {other:?}"),
        }
    }

    /// The typed NULL and the precision/scale metadata must be produced
    /// together, so the declaration `RpcParameter` renders cannot disagree with
    /// the value it serializes. (That the metadata then drives both is covered
    /// by `type_metadata_drives_declaration_and_wire_metadata` in `mssql-tds`.)
    #[test]
    fn default_null_pairs_value_with_metadata() {
        let decimal = |precision, scale| {
            Some(RpcTypeMetadata {
                precision: Some(precision),
                scale: Some(scale),
            })
        };
        let temporal = || {
            Some(RpcTypeMetadata {
                precision: None,
                scale: Some(MAX_DATETIME_SCALE),
            })
        };
        let cases: &[(
            SqlSmallInt,
            usize,
            SqlSmallInt,
            SqlType,
            Option<RpcTypeMetadata>,
        )] = &[
            (SQL_DECIMAL, 12, 3, SqlType::Decimal(None), decimal(12, 3)),
            (SQL_NUMERIC, 38, 0, SqlType::Numeric(None), decimal(38, 0)),
            (SQL_SS_TIME2, 16, 4, SqlType::Time(None), temporal()),
            (
                SQL_TYPE_TIMESTAMP,
                27,
                7,
                SqlType::DateTime2(None),
                temporal(),
            ),
            (
                SQL_SS_TIMESTAMPOFFSET,
                34,
                7,
                SqlType::DateTimeOffset(None),
                temporal(),
            ),
            (SQL_INTEGER, 10, 0, SqlType::Int(None), None),
            (SQL_CHAR, 10, 0, SqlType::Char(None, 10), None),
            (SQL_WVARCHAR, 40, 0, SqlType::NVarchar(None, 40), None),
            // An oversized `ColumnSize` and `i32::MAX` both mean `max`.
            (
                SQL_WVARCHAR,
                OVERSIZED_COLUMN_SIZE,
                0,
                SqlType::NVarcharMax(None),
                None,
            ),
            (SQL_VARCHAR, 9000, 0, SqlType::VarcharMax(None), None),
            (
                SQL_VARBINARY,
                OVERSIZED_COLUMN_SIZE,
                0,
                SqlType::VarBinaryMax(None),
                None,
            ),
        ];
        for (sql_type, column_size, decimal_digits, expected_value, expected_metadata) in cases {
            let mut ind: SqlLen = SQL_NULL_DATA;
            let mut p = default_param(*sql_type, &mut ind);
            p.column_size = *column_size;
            p.decimal_digits = *decimal_digits;
            let (value, metadata) = unsafe { bound_param_to_value(&p) }
                .unwrap_or_else(|e| panic!("conversion failed for {sql_type}: {e:?}"));
            assert_eq!(&value, expected_value, "case: sql_type {sql_type}");
            assert_eq!(&metadata, expected_metadata, "case: sql_type {sql_type}");
        }
    }

    /// A `ColumnSize`/`DecimalDigits` that has no legal T-SQL spelling is
    /// rejected here rather than sent as a malformed declaration.
    #[test]
    fn default_null_rejects_undeclarable_metadata() {
        let cases: &[(SqlSmallInt, usize, SqlSmallInt, ParamBuildError)] = &[
            (SQL_DECIMAL, 0, 0, ParamBuildError::InvalidParameterSize(0)),
            (
                SQL_DECIMAL,
                39,
                0,
                ParamBuildError::InvalidParameterSize(39),
            ),
            // Scale may not exceed precision.
            (SQL_NUMERIC, 5, 6, ParamBuildError::InvalidDecimalDigits(6)),
            (SQL_CHAR, 0, 0, ParamBuildError::InvalidParameterSize(0)),
            (
                SQL_WCHAR,
                4001,
                0,
                ParamBuildError::InvalidParameterSize(4001),
            ),
            (SQL_BINARY, 0, 0, ParamBuildError::InvalidParameterSize(0)),
            (
                SQL_TYPE_TIMESTAMP,
                27,
                8,
                ParamBuildError::InvalidDecimalDigits(8),
            ),
            (
                SQL_SS_TIME2,
                16,
                -1,
                ParamBuildError::InvalidDecimalDigits(-1),
            ),
            (SQL_SS_UDT, 0, 0, ParamBuildError::MissingUdtTypeName),
        ];
        for &(sql_type, column_size, decimal_digits, expected) in cases {
            let mut ind: SqlLen = SQL_NULL_DATA;
            let mut p = default_param(sql_type, &mut ind);
            p.column_size = column_size;
            p.decimal_digits = decimal_digits;
            let err = unsafe { bound_param_to_value(&p) }
                .expect_err(&format!("expected rejection for sql_type {sql_type}"));
            assert_eq!(err, expected, "case: sql_type {sql_type}");
        }
    }

    /// A vector's `ColumnSize` is the client buffer size: header + 4 bytes per
    /// dimension, regardless of the server-side base type.
    #[test]
    fn vector_metadata_round_trips_dimensions() {
        let header = std::mem::size_of::<SqlSsVectorLayout>();
        assert_eq!(
            vector_metadata(header + 3 * SQL_SS_VECTOR_ELEMENT_SIZE, 0).unwrap(),
            (3, VectorBaseType::Float32)
        );
        assert_eq!(
            vector_metadata(header + 3 * SQL_SS_VECTOR_ELEMENT_SIZE, 1).unwrap(),
            (3, VectorBaseType::Float16)
        );
        // Too small for the header is rejected; a partial element rounds down,
        // so 3 payload bytes are no element at all.
        assert_eq!(
            vector_metadata(1, 0).unwrap_err(),
            ParamBuildError::Vector(crate::conversion::vector::VectorError::BufferSize)
        );
        for extra in 1..SQL_SS_VECTOR_ELEMENT_SIZE {
            assert_eq!(
                vector_metadata(header + 3 * SQL_SS_VECTOR_ELEMENT_SIZE + extra, 0).unwrap(),
                (3, VectorBaseType::Float32)
            );
        }
        assert_eq!(
            vector_metadata(header + 3, 0).unwrap_err(),
            ParamBuildError::Vector(crate::conversion::vector::VectorError::Dimension)
        );
        assert_eq!(
            vector_metadata(header, 2).unwrap_err(),
            ParamBuildError::Vector(crate::conversion::vector::VectorError::BaseType)
        );
        // msodbcsql truncates the size to 16 bits, so 65,564 declares
        // vector(3) there; parity registry entry 51.
        assert_eq!(
            vector_metadata(65_536 + header + 3 * SQL_SS_VECTOR_ELEMENT_SIZE, 0).unwrap_err(),
            ParamBuildError::Vector(crate::conversion::vector::VectorError::Dimension)
        );
    }

    #[test]
    fn vector_parameter_arrays_use_struct_stride_with_null_rows() {
        use mssql_tds::test_client_support::rpc_parameter_value;
        for c_type in [SQL_C_SS_VECTOR, SQL_C_BINARY] {
            let mut values = [[1.0f32, -2.0], [99.0, 99.0], [3.5, 4.0]];
            let mut headers = values.each_mut().map(|data| SqlSsVectorLayout {
                dimensions: 2,
                base_type: 1,
                data: data.as_mut_ptr(),
            });
            let size = crate::conversion::vector::buffer_size(2);
            let mut indicators = [size as SqlLen, SQL_NULL_DATA, size as SqlLen];
            let mut binding = param(c_type, headers.as_mut_ptr().cast(), indicators.as_mut_ptr());
            binding.sql_type = SQL_SS_VECTOR;
            // A different shape from the structs: every row, the NULL included,
            // must be declared from its struct, as msodbcsql does.
            binding.column_size = crate::conversion::vector::buffer_size(3);
            binding.decimal_digits = 0;
            binding.buffer_length = size as SqlLen;
            for (row, expected) in values.iter().enumerate() {
                let positioned = binding.for_row(row, 0, SQL_BIND_BY_COLUMN).unwrap();
                let (rpc, _) =
                    unsafe { bound_param_to_rpc(None::<String>, &positioned, None, false) }
                        .unwrap_or_else(|error| panic!("row {row}: {error:?}"));
                let Ok(SqlType::Vector(value, dimensions, base)) = rpc_parameter_value(&rpc) else {
                    panic!("expected vector parameter");
                };
                assert_eq!(
                    (*dimensions, *base),
                    (2, VectorBaseType::Float16),
                    "row {row}"
                );
                if row == 1 {
                    assert!(value.is_none());
                } else {
                    assert_eq!(value.as_ref().unwrap().as_f32(), Some(expected.as_slice()));
                }
            }
        }
    }

    #[test]
    fn vector_native_parameters_use_source_shape_and_typed_null_definition() {
        use crate::api::odbc_types::SQL_C_DEFAULT;
        use crate::conversion::vector::buffer_size;
        use crate::handles::{DbcHandle, DescHandle, OdbcVersion, handle_from_raw};
        use crate::test_support::TestHandles;
        for (c_type, subtype, base) in [
            (SQL_C_DEFAULT, 0, VectorBaseType::Float32),
            (SQL_C_SS_VECTOR, 1, VectorBaseType::Float16),
            (SQL_C_BINARY, 1, VectorBaseType::Float16),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            unsafe { handle_from_raw::<DbcHandle>(h.dbc) }.publish_vector_version(2);
            let mut values = [1.0f32, -2.0, 3.5];
            let mut header = SqlSsVectorLayout {
                dimensions: 3,
                base_type: subtype,
                data: values.as_mut_ptr(),
            };
            let mut indicator = buffer_size(3) as SqlLen;
            assert_eq!(
                unsafe {
                    crate::api::SQLBindParameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        c_type,
                        SQL_SS_VECTOR,
                        buffer_size(3),
                        subtype as SqlSmallInt,
                        (&raw mut header).cast(),
                        indicator,
                        &raw mut indicator,
                    )
                },
                crate::api::odbc_types::SQL_SUCCESS
            );
            let apd = unsafe { handle_from_raw::<DescHandle>(h.apd()) };
            let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            let snapshots = BoundParam::all_from_descriptor_states(
                &apd.inner.lock().unwrap(),
                &ipd.inner.lock().unwrap(),
                OdbcVersion::Odbc3_80,
                false,
            );
            let binding = snapshots[0].as_ref().unwrap().param;
            let (value, _) = unsafe { bound_param_to_value(&binding) }.unwrap();
            match value {
                SqlType::Vector(Some(value), dimensions, actual_base) => {
                    assert_eq!(dimensions, 3);
                    assert_eq!(actual_base, base);
                    assert_eq!(value.as_f32(), Some(&values[..]));
                }
                _ => panic!("expected vector parameter"),
            }
            indicator = SQL_NULL_DATA;
            assert!(matches!(
                unsafe { bound_param_to_value(&binding) }.unwrap().0,
                SqlType::Vector(None, 3, actual_base) if actual_base == base
            ));
            assert_eq!(indicator, SQL_NULL_DATA);
        }
    }

    #[test]
    fn null_pointer_vector_rpc_ignores_shape_but_dae_remains_typed() {
        use crate::conversion::vector::buffer_size;
        use mssql_tds::test_client_support::rpc_parameter_declaration;
        let mut indicator = SQL_NULL_DATA;
        let mut binding = default_param(SQL_SS_VECTOR, &mut indicator);
        binding.c_type = SQL_C_SS_VECTOR;
        binding.parameter_value_ptr = std::ptr::null_mut();
        for (size, subtype) in [(0, 0), (buffer_size(3), 0), (buffer_size(3), 7)] {
            binding.column_size = size;
            binding.decimal_digits = subtype;
            let (rpc, _) =
                unsafe { bound_param_to_rpc("@P1".to_string(), &binding, None, false) }.unwrap();
            assert_eq!(rpc_parameter_declaration(&rpc).unwrap(), "varchar(max)");
        }
        binding.column_size = buffer_size(3);
        for (subtype, declaration) in [(0, "vector(3)"), (1, "vector(3, float16)")] {
            binding.decimal_digits = subtype;
            let (rpc, _) =
                buffered_dae_to_rpc("@P1".into(), &binding, None, &[], true, false).unwrap();
            assert_eq!(rpc_parameter_declaration(&rpc).unwrap(), declaration);
            let template = unsafe {
                buffered_dae_template(
                    Some(ParameterName::numbered(1).unwrap()),
                    &binding,
                    None,
                    false,
                )
            }
            .unwrap();
            assert_eq!(rpc_parameter_declaration(&template).unwrap(), declaration);
        }
    }

    #[test]
    fn a_null_data_at_execution_vector_is_declared_from_column_size() {
        use crate::conversion::vector::buffer_size;
        use mssql_tds::test_client_support::rpc_parameter_declaration;
        for (c_type, base, declared) in [
            (SQL_C_SS_VECTOR, 0, "vector(3)"),
            (SQL_C_BINARY, 1, "vector(3, float16)"),
        ] {
            let mut token = [0u8; 4];
            let mut indicator: SqlLen = SQL_DATA_AT_EXEC;
            let binding = BoundParam {
                input_output_type: SQL_PARAM_INPUT,
                c_type,
                sql_type: SQL_SS_VECTOR,
                column_size: buffer_size(3),
                decimal_digits: base,
                app_datetime_interval_code: None,
                sql_datetime_interval_code: None,
                app_precision: 0,
                app_scale: 0,
                parameter_value_ptr: token.as_mut_ptr().cast(),
                buffer_length: 0,
                strlen_or_ind_ptr: &raw mut indicator,
                octet_length_ptr: &raw mut indicator,
            };
            let (rpc, _) =
                buffered_dae_to_rpc("@P1".into(), &binding, None, &[], true, false).unwrap();
            assert_eq!(
                rpc_parameter_declaration(&rpc).unwrap(),
                declared,
                "{c_type}"
            );
        }
    }

    #[test]
    fn a_buffered_vector_template_never_reads_the_data_at_execution_token() {
        use crate::conversion::vector::buffer_size;
        let mut token = [0xFFu8; 32];
        let mut indicator: SqlLen = SQL_DATA_AT_EXEC;
        let param = BoundParam {
            input_output_type: SQL_PARAM_INPUT,
            c_type: SQL_C_SS_VECTOR,
            sql_type: SQL_SS_VECTOR,
            column_size: buffer_size(3),
            decimal_digits: 0,
            app_datetime_interval_code: None,
            sql_datetime_interval_code: None,
            app_precision: 0,
            app_scale: 0,
            parameter_value_ptr: token.as_mut_ptr().cast(),
            buffer_length: 0,
            strlen_or_ind_ptr: &raw mut indicator,
            octet_length_ptr: &raw mut indicator,
        };
        assert!(
            unsafe {
                buffered_dae_template(
                    Some(ParameterName::numbered(1).unwrap()),
                    &param,
                    None,
                    false,
                )
            }
            .is_ok()
        );
    }

    /// msodbcsql declares a data-at-execution vector from `ColumnSize` and
    /// refuses a `SQL_LEN_DATA_AT_EXEC(n)` that implies another dimension
    /// (`sqlccmd.cpp:7704-7725`), comparing strictly below the offset.
    #[test]
    fn a_data_at_exec_vector_is_shaped_by_its_binding() {
        use crate::conversion::vector::{VectorError, buffer_size};
        let mut binding = BoundParam {
            input_output_type: SQL_PARAM_INPUT,
            c_type: SQL_C_SS_VECTOR,
            sql_type: SQL_SS_VECTOR,
            column_size: buffer_size(3),
            decimal_digits: 0,
            app_datetime_interval_code: None,
            sql_datetime_interval_code: None,
            app_precision: 0,
            app_scale: 0,
            parameter_value_ptr: std::ptr::null_mut(),
            buffer_length: 0,
            strlen_or_ind_ptr: std::ptr::null_mut(),
            octet_length_ptr: std::ptr::null_mut(),
        };
        let len = |n: usize| SQL_LEN_DATA_AT_EXEC_OFFSET - n as SqlLen;
        for (indicator, expected) in [
            (SQL_DATA_AT_EXEC, Ok((3, VectorBaseType::Float32))),
            (
                SQL_LEN_DATA_AT_EXEC_OFFSET,
                Ok((3, VectorBaseType::Float32)),
            ),
            (len(buffer_size(3)), Ok((3, VectorBaseType::Float32))),
            (len(buffer_size(3) + 3), Ok((3, VectorBaseType::Float32))),
            (len(buffer_size(4)), Err(VectorError::BufferSize)),
            (len(10), Err(VectorError::BufferSize)),
        ] {
            let result = dae_vector_shape(&binding, indicator).map_err(|error| match error {
                ParamBuildError::Vector(error) => error,
                other => panic!("unexpected {other:?}"),
            });
            assert_eq!(result, expected, "indicator {indicator}");
        }

        let put = |dimensions: i16, base_type: i32| {
            let mut bytes = vec![0u8; buffer_size(4)];
            unsafe {
                bytes
                    .as_mut_ptr()
                    .cast::<SqlSsVectorLayout>()
                    .write_unaligned(SqlSsVectorLayout {
                        dimensions,
                        base_type,
                        data: std::ptr::null_mut(),
                    })
            };
            bytes.truncate(buffer_size(dimensions as usize));
            bytes
        };
        for (buffer, expected) in [
            (put(3, 0), Ok("vector(3)")),
            (put(4, 0), Err(VectorError::BufferSize)),
            (put(3, 1), Err(VectorError::BaseType)),
        ] {
            let result = buffered_dae_to_rpc("@P1".into(), &binding, None, &buffer, false, false)
                .map(|(rpc, _)| {
                    mssql_tds::test_client_support::rpc_parameter_declaration(&rpc).unwrap()
                })
                .map_err(|error| match error {
                    ParamBuildError::Vector(error) => error,
                    other => panic!("unexpected {other:?}"),
                });
            assert_eq!(result, expected.map(String::from));
        }
        binding.decimal_digits = 1;
        assert!(
            buffered_dae_to_rpc("@P1".into(), &binding, None, &put(3, 1), false, false).is_ok(),
            "a FLOAT16 binding takes a FLOAT16 struct"
        );
    }

    /// msodbcsql takes a data-at-execution vector's shape from `ColumnSize`
    /// and never reads the bound struct (`sqlccmd.cpp:7698-7700`), for both
    /// `SQL_DATA_AT_EXEC` and `SQL_LEN_DATA_AT_EXEC(n)`. The value pointer is
    /// an application token there, so checking it as a struct against a
    /// `BufferLength` of 0 would report `22027` instead.
    #[test]
    fn a_data_at_exec_vector_skips_the_struct_check() {
        use crate::conversion::vector::buffer_size;
        let mut token = SqlSsVectorLayout {
            dimensions: 0,
            base_type: 0,
            data: std::ptr::null_mut(),
        };
        for indicator in [
            SQL_DATA_AT_EXEC,
            SQL_LEN_DATA_AT_EXEC_OFFSET,
            SQL_LEN_DATA_AT_EXEC_OFFSET - 28,
        ] {
            let mut indicator = indicator;
            let param = BoundParam {
                input_output_type: SQL_PARAM_INPUT,
                c_type: SQL_C_SS_VECTOR,
                sql_type: SQL_SS_VECTOR,
                column_size: buffer_size(3),
                decimal_digits: 0,
                app_datetime_interval_code: None,
                sql_datetime_interval_code: None,
                app_precision: 0,
                app_scale: 0,
                parameter_value_ptr: (&raw mut token).cast(),
                buffer_length: 0,
                strlen_or_ind_ptr: &raw mut indicator,
                octet_length_ptr: &raw mut indicator,
            };
            assert!(
                matches!(unsafe { vector_struct_shape(&param) }, Ok(None)),
                "indicator {indicator}"
            );
            assert!(
                matches!(
                    unsafe { bound_param_to_rpc(Some("@P1".into()), &param, None, false) },
                    Err(ParamBuildError::DataAtExecNotStaged)
                ),
                "indicator {indicator}"
            );
        }
    }

    #[test]
    fn a_vector_value_checks_buffer_length_before_its_shape() {
        use crate::conversion::vector::{VectorError, buffer_size};
        let mut values = [1.0f32; 3];
        let data = values.as_mut_ptr();
        // (dimensions, data, BufferLength, indicator, expected): msodbcsql
        // compares `BufferLength` with the size the struct needs before it
        // checks the dimension or the element array (`sqlccmd.cpp:7745-7773`).
        let cases = [
            (
                0,
                data,
                buffer_size(3),
                buffer_size(3),
                Err(VectorError::BufferSize),
            ),
            (
                3,
                std::ptr::null_mut(),
                buffer_size(3),
                buffer_size(3),
                Err(VectorError::BufferSize),
            ),
            (
                0,
                data,
                buffer_size(0),
                buffer_size(0),
                Err(VectorError::Dimension),
            ),
            (
                3,
                data,
                buffer_size(3),
                buffer_size(2),
                Err(VectorError::BufferSize),
            ),
            (3, data, buffer_size(3), buffer_size(3), Ok(())),
        ];
        for (dimensions, data, buffer_length, length, expected) in cases {
            let mut header = SqlSsVectorLayout {
                dimensions,
                base_type: 0,
                data,
            };
            let mut indicator = length as SqlLen;
            let param = BoundParam {
                input_output_type: SQL_PARAM_INPUT,
                c_type: SQL_C_SS_VECTOR,
                sql_type: SQL_SS_VECTOR,
                column_size: 0,
                decimal_digits: 0,
                app_datetime_interval_code: None,
                sql_datetime_interval_code: None,
                app_precision: 0,
                app_scale: 0,
                parameter_value_ptr: (&raw mut header).cast(),
                buffer_length: buffer_length as SqlLen,
                strlen_or_ind_ptr: &raw mut indicator,
                octet_length_ptr: &raw mut indicator,
            };
            let result = unsafe { bound_param_to_rpc(Some("@P1".into()), &param, None, false) }
                .map(|_| ())
                .map_err(|error| match error {
                    ParamBuildError::Vector(error) => error,
                    other => panic!("unexpected {other:?}"),
                });
            assert_eq!(
                result, expected,
                "dimensions {dimensions}, BufferLength {buffer_length}, length {length}"
            );
        }
    }

    #[test]
    fn a_null_vector_with_a_struct_is_declared_from_the_struct() {
        use crate::conversion::vector::{VectorError, buffer_size};
        use mssql_tds::test_client_support::rpc_parameter_declaration;
        let mut values = [0.0f32; 4];
        let mut header = SqlSsVectorLayout {
            dimensions: 4,
            base_type: 1,
            data: values.as_mut_ptr(),
        };
        let mut indicator: SqlLen = SQL_NULL_DATA;
        let header_ptr = &raw mut header;
        let indicator_ptr = &raw mut indicator;
        let param = move |buffer_length: usize| BoundParam {
            input_output_type: SQL_PARAM_INPUT,
            c_type: SQL_C_SS_VECTOR,
            sql_type: SQL_SS_VECTOR,
            column_size: buffer_size(3),
            decimal_digits: 0,
            app_datetime_interval_code: None,
            sql_datetime_interval_code: None,
            app_precision: 0,
            app_scale: 0,
            parameter_value_ptr: header_ptr.cast(),
            buffer_length: buffer_length as SqlLen,
            strlen_or_ind_ptr: indicator_ptr,
            octet_length_ptr: indicator_ptr,
        };
        let declare = |param: &BoundParam| unsafe {
            match vector_struct_shape(param)? {
                Some(value) => Ok(value),
                None => typed_null(param.sql_type, param.column_size, 0, None).map(|v| v.0),
            }
        };
        let shape = |result: Result<SqlType, ParamBuildError>| match result {
            Ok(SqlType::Vector(None, dimensions, base)) => Ok((dimensions, base)),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(ParamBuildError::Vector(error)) => Err(error),
            Err(other) => panic!("unexpected {other:?}"),
        };

        assert_eq!(
            shape(declare(&param(buffer_size(4)))),
            Ok((4, VectorBaseType::Float16))
        );
        for (column_size, decimal_digits) in [(0, 0), (17, 0), (buffer_size(4), 5)] {
            let mut binding = param(buffer_size(4));
            binding.column_size = column_size;
            binding.decimal_digits = decimal_digits;
            let (rpc, _) =
                unsafe { bound_param_to_rpc(Some("@P1".into()), &binding, None, false) }.unwrap();
            assert_eq!(
                rpc_parameter_declaration(&rpc).unwrap(),
                "vector(4, float16)",
                "ColumnSize {column_size} / DecimalDigits {decimal_digits} are not read"
            );
        }
        assert_eq!(
            shape(declare(&param(buffer_size(3)))),
            Err(VectorError::BufferSize)
        );
        let mut null_pointer = param(buffer_size(4));
        null_pointer.parameter_value_ptr = std::ptr::null_mut();
        assert_eq!(
            shape(declare(&null_pointer)),
            Ok((3, VectorBaseType::Float32)),
            "a NULL value pointer keeps the ColumnSize shape"
        );

        unsafe { (*header_ptr).data = std::ptr::null_mut() };
        assert_eq!(
            shape(declare(&param(size_of::<SqlSsVectorLayout>()))),
            Ok((4, VectorBaseType::Float16))
        );
        unsafe { (*header_ptr).dimensions = 0 };
        assert_eq!(
            shape(declare(&param(size_of::<SqlSsVectorLayout>()))),
            Err(VectorError::Dimension)
        );
        unsafe { (*header_ptr).dimensions = -1 };
        assert_eq!(
            shape(declare(&param(size_of::<SqlSsVectorLayout>()))),
            Err(VectorError::Dimension),
            "without an element array, msodbcsql's size check passes and the dimension fails"
        );
        unsafe { (*header_ptr).data = values.as_mut_ptr() };
        assert_eq!(
            shape(declare(&param(buffer_size(4)))),
            Err(VectorError::BufferSize),
            "with an element array, msodbcsql's size check fails first"
        );
        unsafe {
            (*header_ptr).data = std::ptr::null_mut();
            (*header_ptr).dimensions = 4;
            (*header_ptr).base_type = 7;
        }
        assert_eq!(
            shape(declare(&param(size_of::<SqlSsVectorLayout>()))),
            Err(VectorError::BaseType)
        );
    }
}
