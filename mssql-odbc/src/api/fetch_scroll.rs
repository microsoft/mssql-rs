// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLFetchScroll: block fetch of a rowset into the columns
//! bound by `SQLBindCol`.
//!
//! This is the columnar path `mssql-python` uses for `fetchmany` / `fetchall`:
//! `SQL_ATTR_ROW_ARRAY_SIZE` rows are pulled in one call and written into the
//! application's per-column arrays, with `*rows_fetched_ptr` reporting how many
//! arrived and the row status array reporting each row's outcome.
//!
//! Only `SQL_FETCH_NEXT` is served — the cursor is forward-only — and only
//! column-wise binding, which is the ODBC default and what `mssql-python` uses.
//!
//! Values are converted by the same core `SQLGetData` uses, so a column reads
//! the same either way. The difference is cadence: `SQLGetData` may return a
//! long value in chunks across repeated calls, whereas a bound column gets one
//! shot at a fixed-size buffer and reports `01004` if the value does not fit.

use std::borrow::Cow;

use tracing::{debug, error};

use mssql_tds::connection::tds_client::{BufferedRowPoll, CursorColumn, CursorPoll, ResultSet};
use mssql_tds::datatypes::column_values::{
    ColumnValues, SqlDate, SqlDateTime, SqlDateTime2, SqlDateTimeOffset, SqlMoney,
    SqlSmallDateTime, SqlSmallMoney, SqlTime, SqlXml,
};
use mssql_tds::datatypes::decoder::DecimalParts;
use mssql_tds::datatypes::row_writer::RowWriter;
use mssql_tds::datatypes::sql_json::SqlJson;
use mssql_tds::datatypes::sql_string::{EncodingType, SqlString, get_encoding_type};
use mssql_tds::datatypes::sql_vector::SqlVector;
use mssql_tds::datatypes::sqldatatypes::TdsDataType;
use mssql_tds::encoding_rs;
use mssql_tds::error::{Error as TdsError, SqlInfoMessage};
use mssql_tds::query::metadata::PlpEncoding;
use uuid::Uuid;

use super::sqlstate::*;
use crate::api::describe_col::odbc_sql_type;
use crate::api::exec_common::post_claim_error;
use crate::api::exec_common::{
    RowDelivery, is_continued_statement_error, release_busy_if_row_exhausted,
};
use crate::api::get_data::{
    TextError, column_value_to_bytes, column_value_to_text, convert_typed_c,
    converted_narrow_indicator, decode_narrow_into_pending, hex_buffer_elements,
    utf16le_chunk_to_utf8, widen_into_pending,
};
use crate::api::odbc_types::{
    SQL_BIND_BY_COLUMN, SQL_C_BINARY, SQL_C_BIT, SQL_C_CHAR, SQL_C_DEFAULT, SQL_C_DOUBLE,
    SQL_C_FLOAT, SQL_C_GUID, SQL_C_SBIGINT, SQL_C_SLONG, SQL_C_SS_TIME2, SQL_C_SS_TIMESTAMPOFFSET,
    SQL_C_SS_VECTOR, SQL_C_SSHORT, SQL_C_STINYINT, SQL_C_TINYINT, SQL_C_TYPE_DATE, SQL_C_TYPE_TIME,
    SQL_C_TYPE_TIMESTAMP, SQL_C_UBIGINT, SQL_C_ULONG, SQL_C_USHORT, SQL_C_UTINYINT, SQL_C_WCHAR,
    SQL_ERROR, SQL_FETCH_NEXT, SQL_INVALID_HANDLE, SQL_NO_DATA, SQL_NO_TOTAL, SQL_NULL_DATA,
    SQL_ROW_ERROR, SQL_ROW_NOROW, SQL_ROW_SUCCESS, SQL_ROW_SUCCESS_WITH_INFO, SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO, SqlDateStruct, SqlGuid, SqlHandle, SqlLen, SqlPointer, SqlReturn,
    SqlSmallInt, SqlSsTime2Struct, SqlSsTimestampoffsetStruct, SqlTimestampStruct, SqlULen,
    SqlUSmallInt, SqlWChar,
};
use crate::api::type_rules::resolve_default_c_type;
use crate::api::util::{
    copy_cp1252_with_nul, copy_utf16le_with_nul, copy_with_nul, is_cp1252, is_surrogate_pair,
    write_if_some,
};
use crate::conversion::datetime::DateTimeParts;
use crate::conversion::error::{ConvError, ConvOk};
use crate::conversion::fetch_convert::{
    TextOutput, date_parts, datetime2_parts, datetimeoffset_parts, is_typed_c_target, time_parts,
};
use crate::conversion::numeric_text::{ExactNumeric, TextFit, fit_text};
use crate::error::{free_errors, post_sql_error};
use crate::handles::OdbcVersion;
use crate::handles::stmt::{
    BufferedGetDataRow, ColumnBinding, STMT_STATE_CURSOR_OPEN, STMT_STATE_FETCH_IN_PROGRESS,
    StmtState,
};
use crate::handles::wire::{ClaimPolicy, LeaseReturn, WireOwner};
use crate::handles::{DescHandle, HandleType, StmtHandle, handle_from_raw};
use mssql_tds::datatypes::decoder::DECIMAL_STR_LEN;

#[derive(Clone, Copy)]
struct PlpColumnInfo {
    wire_encoding: PlpEncoding,
    text_encoding: Option<EncodingType>,
}

impl BufferedGetDataRow {
    /// Creates an empty row, reusing the supplied row's allocations when its
    /// column shape permits it.
    ///
    /// The reusable row is consumed and all per-row state is reset.
    fn empty(reusable: &mut Option<Self>, column_count: usize) -> Self {
        let mut row = reusable.take().unwrap_or_else(|| Self {
            values: Vec::new(),
            variant_bases: Vec::new(),
            consumed: 0,
            wire_deferred: false,
        });
        if row.values.len() != column_count {
            row.values.clear();
            row.values.resize_with(column_count, || None);
        }
        if row.variant_bases.len() != column_count {
            row.variant_bases.clear();
            row.variant_bases.resize(column_count, None);
        } else {
            row.variant_bases.fill(None);
        }
        row.consumed = 0;
        row.wire_deferred = false;
        row
    }

    /// Drops unread buffered values before zero-based column `col`.
    ///
    /// Slots already covered by `consumed` are not touched again.
    pub(crate) fn discard_before(&mut self, col: usize) {
        let end = col.min(self.values.len());
        for value in self.values.iter_mut().take(end).skip(self.consumed) {
            *value = None;
        }
        self.consumed = self.consumed.max(end);
    }

    fn write_value(&mut self, col: usize, value: ColumnValues) {
        if let Some(slot) = self.values.get_mut(col) {
            *slot = Some(value);
        }
    }

    /// Clears values and variant metadata from zero-based column `col` onward
    /// because those columns remain owned by the wire cursor.
    fn defer_from(&mut self, col: usize) {
        for slot in self.values.iter_mut().skip(col) {
            *slot = None;
        }
        for slot in self.variant_bases.iter_mut().skip(col) {
            *slot = None;
        }
    }
}

impl RowWriter for BufferedGetDataRow {
    fn write_null(&mut self, col: usize) {
        self.write_value(col, ColumnValues::Null);
    }

    fn write_variant_base_type(&mut self, col: usize, base: TdsDataType) {
        if let Some(slot) = self.variant_bases.get_mut(col) {
            *slot = Some(base);
        }
    }

    fn write_bool(&mut self, col: usize, val: bool) {
        self.write_value(col, ColumnValues::Bit(val));
    }

    fn write_u8(&mut self, col: usize, val: u8) {
        self.write_value(col, ColumnValues::TinyInt(val));
    }

    fn write_i16(&mut self, col: usize, val: i16) {
        self.write_value(col, ColumnValues::SmallInt(val));
    }

    fn write_i32(&mut self, col: usize, val: i32) {
        self.write_value(col, ColumnValues::Int(val));
    }

    fn write_i64(&mut self, col: usize, val: i64) {
        self.write_value(col, ColumnValues::BigInt(val));
    }

    fn write_f32(&mut self, col: usize, val: f32) {
        self.write_value(col, ColumnValues::Real(val));
    }

    fn write_f64(&mut self, col: usize, val: f64) {
        self.write_value(col, ColumnValues::Float(val));
    }

    fn write_string(&mut self, col: usize, bytes: Cow<'_, [u8]>, encoding_type: EncodingType) {
        if let Some(Some(ColumnValues::String(existing))) = self.values.get_mut(col)
            && existing.encoding_type() == &encoding_type
        {
            existing.bytes.clear();
            existing.bytes.extend_from_slice(&bytes);
            return;
        }
        self.write_value(
            col,
            ColumnValues::String(SqlString::new(bytes.into_owned(), encoding_type)),
        );
    }

    fn write_bytes(&mut self, col: usize, bytes: Cow<'_, [u8]>) {
        self.write_value(col, ColumnValues::Bytes(bytes.into_owned()));
    }

    fn write_decimal(&mut self, col: usize, val: DecimalParts) {
        self.write_value(col, ColumnValues::Decimal(val));
    }

    fn write_numeric(&mut self, col: usize, val: DecimalParts) {
        self.write_value(col, ColumnValues::Numeric(val));
    }

    fn write_date(&mut self, col: usize, val: SqlDate) {
        self.write_value(col, ColumnValues::Date(val));
    }

    fn write_time(&mut self, col: usize, val: SqlTime) {
        self.write_value(col, ColumnValues::Time(val));
    }

    fn write_datetime(&mut self, col: usize, val: SqlDateTime) {
        self.write_value(col, ColumnValues::DateTime(val));
    }

    fn write_smalldatetime(&mut self, col: usize, val: SqlSmallDateTime) {
        self.write_value(col, ColumnValues::SmallDateTime(val));
    }

    fn write_datetime2(&mut self, col: usize, val: SqlDateTime2) {
        self.write_value(col, ColumnValues::DateTime2(val));
    }

    fn write_datetimeoffset(&mut self, col: usize, val: SqlDateTimeOffset) {
        self.write_value(col, ColumnValues::DateTimeOffset(val));
    }

    fn write_money(&mut self, col: usize, val: SqlMoney) {
        self.write_value(col, ColumnValues::Money(val));
    }

    fn write_smallmoney(&mut self, col: usize, val: SqlSmallMoney) {
        self.write_value(col, ColumnValues::SmallMoney(val));
    }

    fn write_uuid(&mut self, col: usize, val: Uuid) {
        self.write_value(col, ColumnValues::Uuid(val));
    }

    fn write_xml(&mut self, col: usize, val: SqlXml) {
        self.write_value(col, ColumnValues::Xml(val));
    }

    fn write_json(&mut self, col: usize, val: SqlJson) {
        self.write_value(col, ColumnValues::Json(val));
    }

    fn write_vector(&mut self, col: usize, val: SqlVector) {
        self.write_value(col, ColumnValues::Vector(val));
    }

    fn end_row(&mut self) {}
}

/// Implements SQLFetchScroll for the current forward-only result set.
///
/// # Safety
/// `statement_handle` must be a valid `StmtHandle` or null.
/// Every active bound-column data buffer must be writable for
/// `SQL_ATTR_ROW_ARRAY_SIZE` elements of `BufferLength` bytes for a character
/// or binary target, or of the full C type size for a fixed-width target, even
/// when `BufferLength` is zero or smaller. Its indicator and octet-length
/// arrays must each be writable for `SQL_ATTR_ROW_ARRAY_SIZE` `SqlLen` values.
/// When `SQL_ATTR_ROW_BIND_OFFSET_PTR` is non-null, these bound-buffer extents
/// begin at the base plus the pointed-to byte offset, so each allocation must
/// also cover that leading displacement.
/// `SQL_ATTR_ROWS_FETCHED_PTR` must be writable for one `SqlULen`,
/// `SQL_ATTR_ROW_STATUS_PTR` for `SQL_ATTR_ROW_ARRAY_SIZE` `SqlUSmallInt`
/// values, and `SQL_ATTR_ROW_BIND_OFFSET_PTR` must be readable for one
/// `SqlULen`, whenever those attributes are non-null.
pub(crate) unsafe fn sql_fetch_scroll(
    statement_handle: SqlHandle,
    fetch_orientation: SqlSmallInt,
    fetch_offset: SqlLen,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLFetchScroll",
        statement_handle,
        debug!(
            ?statement_handle,
            fetch_orientation, fetch_offset, "SQLFetchScroll called"
        ),
        unsafe { sql_fetch_scroll_impl(statement_handle, fetch_orientation, fetch_offset) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
/// Every active bound-column data buffer must be writable for
/// `SQL_ATTR_ROW_ARRAY_SIZE` elements of `BufferLength` bytes for a character
/// or binary target, or of the full C type size for a fixed-width target, even
/// when `BufferLength` is zero or smaller. Its indicator and octet-length
/// arrays must each be writable for `SQL_ATTR_ROW_ARRAY_SIZE` `SqlLen` values.
/// When `SQL_ATTR_ROW_BIND_OFFSET_PTR` is non-null, these bound-buffer extents
/// begin at the base plus the pointed-to byte offset, so each allocation must
/// also cover that leading displacement.
/// `SQL_ATTR_ROWS_FETCHED_PTR` must be writable for one `SqlULen`,
/// `SQL_ATTR_ROW_STATUS_PTR` for `SQL_ATTR_ROW_ARRAY_SIZE` `SqlUSmallInt`
/// values, and `SQL_ATTR_ROW_BIND_OFFSET_PTR` must be readable for one
/// `SqlULen`, whenever those attributes are non-null.
pub(crate) unsafe fn sql_fetch_scroll_impl(
    statement_handle: SqlHandle,
    fetch_orientation: SqlSmallInt,
    fetch_offset: SqlLen,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLFetchScroll: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }
    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(stmt.object_type, HandleType::Stmt);
    fetch_scroll_safe(statement_handle, stmt, fetch_orientation, fetch_offset)
}

/// Why a bound column write did not land exactly, so the row can report the
/// same SQLSTATE `SQLGetData` would have for the identical value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RowIssue {
    /// 01004 — the value did not fit the bound buffer.
    StringTruncated,
    /// 01000 — the client code page replaced an unrepresentable character.
    CodePageLoss,
    /// Retain both diagnostics when a lossy prefix also fills the buffer.
    StringTruncatedWithCodePageLoss,
    /// 01S07 — fractional digits were dropped to fit the target.
    FractionalTruncated,
    /// 22003 — numeric value out of the target's range.
    OutOfRange,
    /// 22007 — a decoded datetime field or value is out of range.
    InvalidDatetimeFormat,
    /// 22008 — datetime arithmetic overflowed.
    DatetimeFieldOverflow,
    /// 07006 — the source type cannot convert to the requested target.
    Restricted,
    /// 22018 — the payload is not a valid literal for the target.
    InvalidCharacter,
    /// 22002 — NULL arrived with no indicator to report it through.
    IndicatorRequired,
    /// HYC00 — a target or source this driver does not deliver yet.
    Unsupported,
    /// HY000 — a required platform service failed during conversion.
    Internal,
    Vector(crate::conversion::vector::VectorError),
}

impl RowIssue {
    pub(crate) fn post(self, stmt_state: &mut StmtState) {
        match self {
            RowIssue::StringTruncated => post_diag(stmt_state, WARN_STRING_TRUNCATION),
            RowIssue::CodePageLoss => post_diag(stmt_state, WARN_CODE_PAGE_CONVERSION_LOSS),
            RowIssue::StringTruncatedWithCodePageLoss => {
                post_diag(stmt_state, WARN_STRING_TRUNCATION);
                post_diag(stmt_state, WARN_CODE_PAGE_CONVERSION_LOSS);
            }
            RowIssue::FractionalTruncated => post_diag(stmt_state, WARN_FRACTIONAL_TRUNCATION),
            RowIssue::OutOfRange => post_diag(stmt_state, ERR_NUMERIC_OUT_OF_RANGE),
            RowIssue::InvalidDatetimeFormat => post_diag(stmt_state, ERR_INVALID_DATETIME_FORMAT),
            RowIssue::DatetimeFieldOverflow => post_diag(stmt_state, ERR_DATETIME_FIELD_OVERFLOW),
            RowIssue::Restricted => post_diag(stmt_state, ERR_RESTRICTED_DATA_TYPE),
            RowIssue::InvalidCharacter => post_diag(stmt_state, ERR_INVALID_CHARACTER_VALUE),
            RowIssue::IndicatorRequired => post_diag(stmt_state, ERR_INDICATOR_REQUIRED),
            RowIssue::Internal => post_diag(stmt_state, ERR_INTERNAL_CONVERSION),
            RowIssue::Vector(error) => post_diag(stmt_state, error.diag()),
            RowIssue::Unsupported => post_sql_error(
                stmt_state,
                SQLSTATE_HYC00,
                0,
                "Column type conversion not yet implemented",
            ),
        }
    }
}

/// The per-row outcome recorded in the row status array.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RowOutcome {
    Success,
    Info(RowIssue),
    Error(RowIssue),
}

impl RowOutcome {
    /// The ODBC-defined status, the same through `SQLFetch` and
    /// `SQLFetchScroll`. Deliberately unlike msodbcsql, whose `FetchRows`
    /// reports a warned row as `SQL_ROW_ERROR` through `SQLFetch` (measured,
    /// 18.6.2.1): that would make applications drop rows they were given.
    /// Pinned by e2e `TruncatedRowStatusThroughSQLFetchAndSQLFetchScroll`.
    fn status(self) -> SqlUSmallInt {
        match self {
            RowOutcome::Success => SQL_ROW_SUCCESS,
            RowOutcome::Info(_) => SQL_ROW_SUCCESS_WITH_INFO,
            RowOutcome::Error(_) => SQL_ROW_ERROR,
        }
    }

    fn issue(self) -> Option<RowIssue> {
        match self {
            RowOutcome::Success => None,
            RowOutcome::Info(i) | RowOutcome::Error(i) => Some(i),
        }
    }

    /// Keeps the worst outcome seen while filling one row, so a row that both
    /// truncated one column and failed another reports the failure.
    fn merge(self, other: RowOutcome) -> RowOutcome {
        match (self, other) {
            (e @ RowOutcome::Error(_), _) => e,
            (_, e @ RowOutcome::Error(_)) => e,
            (
                RowOutcome::Info(RowIssue::StringTruncated),
                RowOutcome::Info(RowIssue::CodePageLoss),
            )
            | (
                RowOutcome::Info(RowIssue::CodePageLoss),
                RowOutcome::Info(RowIssue::StringTruncated),
            )
            | (RowOutcome::Info(RowIssue::StringTruncatedWithCodePageLoss), RowOutcome::Info(_))
            | (RowOutcome::Info(_), RowOutcome::Info(RowIssue::StringTruncatedWithCodePageLoss)) => {
                RowOutcome::Info(RowIssue::StringTruncatedWithCodePageLoss)
            }
            (i @ RowOutcome::Info(_), _) => i,
            (_, i @ RowOutcome::Info(_)) => i,
            _ => RowOutcome::Success,
        }
    }
}

/// Writes one decoded TDS row into the application buffers bound by column.
///
/// `next_binding` and `last_column_read` survive a packet-boundary continuation,
/// so the same instance must be passed back when the TDS decoder pauses mid-row.
struct BoundRowWriter<'a> {
    /// Ordered snapshot of the statement's bound columns.
    bindings: &'a [ColumnBinding],
    /// Next binding that may match an incoming wire column.
    next_binding: usize,
    /// Zero-based destination row within each bound column array.
    row_index: usize,
    /// Byte displacement from `SQL_ATTR_ROW_BIND_OFFSET_PTR`.
    bind_offset: usize,
    text_output: TextOutput,
    /// Worst conversion outcome observed for this row.
    outcome: RowOutcome,
    /// Highest bound column ordinal consumed from the row.
    last_column_read: usize,
}

// The ODBC call owns the bound buffers for the duration of the synchronous
// fetch. Moving its decode future between threads cannot make the pointers
// concurrently accessible.
unsafe impl Send for BoundRowWriter<'_> {}

impl<'a> BoundRowWriter<'a> {
    /// Starts writing one row at its rowset slot and bind-offset displacement.
    fn new(
        bindings: &'a [ColumnBinding],
        row_index: usize,
        bind_offset: usize,
        text_output: TextOutput,
    ) -> BoundRowWriter<'a> {
        BoundRowWriter {
            bindings,
            next_binding: 0,
            row_index,
            bind_offset,
            text_output,
            outcome: RowOutcome::Success,
            last_column_read: 0,
        }
    }

    /// Advances the ordered binding cursor to `col`, returning its binding when
    /// present and skipping unbound columns without losing the wire ordinal.
    fn take_binding(&mut self, col: usize) -> Option<&'a ColumnBinding> {
        let ordinal = col + 1;
        while self
            .bindings
            .get(self.next_binding)
            .is_some_and(|binding| usize::from(binding.column_number) < ordinal)
        {
            self.next_binding += 1;
        }
        let binding = self.bindings.get(self.next_binding)?;
        if usize::from(binding.column_number) != ordinal {
            return None;
        }
        self.next_binding += 1;
        self.last_column_read = ordinal;
        Some(binding)
    }

    /// Sends a materialized value through the established conversion path.
    fn write_value(&mut self, col: usize, value: ColumnValues) {
        let Some(binding) = self.take_binding(col) else {
            return;
        };
        let delivered = unsafe {
            deliver_bound(
                binding,
                self.row_index,
                self.bind_offset,
                &value,
                self.text_output,
            )
        };
        self.outcome = self.outcome.merge(delivered);
    }

    /// Delivers a number through [`deliver_number`] without first passing
    /// `deliver_bound`'s checks for other value kinds, which cost about 70
    /// instructions per decimal cell (Linux callgrind, bound rowset fetch).
    fn write_number(&mut self, col: usize, value: ColumnValues) {
        let Some(binding) = self.take_binding(col) else {
            return;
        };
        let (row_index, bind_offset, text_output) =
            (self.row_index, self.bind_offset, self.text_output);
        let delivered = unsafe {
            ExactNumeric::from_value(&value)
                .and_then(|number| {
                    deliver_number(binding, row_index, bind_offset, number, text_output)
                })
                .unwrap_or_else(|| {
                    deliver_bound(binding, row_index, bind_offset, &value, text_output)
                })
        };
        self.outcome = self.outcome.merge(delivered);
    }

    /// Writes `value` directly when the bound C type is exact, otherwise lazily
    /// materializes the equivalent `ColumnValues` for normal conversion.
    fn write_exact<T, F>(&mut self, col: usize, target_type: SqlSmallInt, value: T, fallback: F)
    where
        T: Copy,
        F: FnOnce() -> ColumnValues,
    {
        let Some(binding) = self.take_binding(col) else {
            return;
        };
        let delivered = if binding.target_type == target_type {
            unsafe { deliver_fixed_bound(binding, self.row_index, self.bind_offset, value) }
        } else {
            unsafe {
                deliver_bound(
                    binding,
                    self.row_index,
                    self.bind_offset,
                    &fallback(),
                    self.text_output,
                )
            }
        };
        self.outcome = self.outcome.merge(delivered);
    }

    /// Converts temporal parts directly into the matching ODBC struct, retaining
    /// the normal conversion path for other C targets.
    fn write_temporal<T, P, C, V>(
        &mut self,
        col: usize,
        target_type: SqlSmallInt,
        parts: P,
        convert: C,
        value: V,
    ) where
        T: Copy,
        P: FnOnce() -> Result<DateTimeParts, ConvError>,
        C: FnOnce(DateTimeParts) -> T,
        V: FnOnce() -> ColumnValues,
    {
        let Some(binding) = self.take_binding(col) else {
            return;
        };
        let delivered = if binding.target_type == target_type {
            match parts() {
                Ok(parts) => unsafe {
                    deliver_fixed_bound(binding, self.row_index, self.bind_offset, convert(parts))
                },
                Err(error) => typed_conv_outcome(Err(error)),
            }
        } else {
            unsafe {
                deliver_bound(
                    binding,
                    self.row_index,
                    self.bind_offset,
                    &value(),
                    self.text_output,
                )
            }
        };
        self.outcome = self.outcome.merge(delivered);
    }
}

impl RowWriter for BoundRowWriter<'_> {
    /// Reports NULL through the bound indicator without disturbing fixed-width data.
    fn write_null(&mut self, col: usize) {
        self.write_value(col, ColumnValues::Null);
    }

    /// Writes a `bit` directly when the target is `SQL_C_BIT`.
    fn write_bool(&mut self, col: usize, val: bool) {
        self.write_exact(col, SQL_C_BIT, u8::from(val), || ColumnValues::Bit(val));
    }

    /// Writes a `tinyint` directly when the target is `SQL_C_UTINYINT`.
    fn write_u8(&mut self, col: usize, val: u8) {
        self.write_exact(col, SQL_C_UTINYINT, val, || ColumnValues::TinyInt(val));
    }

    /// Writes a `smallint` directly when the target is `SQL_C_SSHORT`.
    fn write_i16(&mut self, col: usize, val: i16) {
        self.write_exact(col, SQL_C_SSHORT, val, || ColumnValues::SmallInt(val));
    }

    /// Writes an `int` directly when the target is `SQL_C_SLONG`.
    fn write_i32(&mut self, col: usize, val: i32) {
        self.write_exact(col, SQL_C_SLONG, val, || ColumnValues::Int(val));
    }

    /// Writes a `bigint` directly when the target is `SQL_C_SBIGINT`.
    fn write_i64(&mut self, col: usize, val: i64) {
        self.write_exact(col, SQL_C_SBIGINT, val, || ColumnValues::BigInt(val));
    }

    /// Writes a `real` directly when the target is `SQL_C_FLOAT`.
    fn write_f32(&mut self, col: usize, val: f32) {
        self.write_exact(col, SQL_C_FLOAT, val, || ColumnValues::Real(val));
    }

    /// Writes a `float` directly when the target is `SQL_C_DOUBLE`.
    fn write_f64(&mut self, col: usize, val: f64) {
        self.write_exact(col, SQL_C_DOUBLE, val, || ColumnValues::Float(val));
    }

    /// Delivers borrowed wire text directly when its encoding matches the target.
    fn write_string(&mut self, col: usize, bytes: Cow<'_, [u8]>, encoding: EncodingType) {
        let Some(binding) = self.take_binding(col) else {
            return;
        };
        let delivered = unsafe {
            deliver_encoded_string(
                binding,
                self.row_index,
                self.bind_offset,
                bytes,
                encoding,
                self.text_output,
            )
        };
        self.outcome = self.outcome.merge(delivered);
    }

    /// Copies `SQL_C_BINARY` targets straight from the borrowed bytes; other
    /// targets take the established conversion path.
    fn write_bytes(&mut self, col: usize, bytes: Cow<'_, [u8]>) {
        let Some(binding) = self.take_binding(col) else {
            return;
        };
        let delivered = if binding.target_type == SQL_C_BINARY {
            unsafe { deliver_binary(binding, self.row_index, self.bind_offset, &bytes) }
        } else {
            unsafe {
                deliver_bound(
                    binding,
                    self.row_index,
                    self.bind_offset,
                    &ColumnValues::Bytes(bytes.into_owned()),
                    self.text_output,
                )
            }
        };
        self.outcome = self.outcome.merge(delivered);
    }

    fn write_decimal(&mut self, col: usize, val: DecimalParts) {
        self.write_number(col, ColumnValues::Decimal(val));
    }

    fn write_numeric(&mut self, col: usize, val: DecimalParts) {
        self.write_number(col, ColumnValues::Numeric(val));
    }

    /// Writes a `date` directly into `SQL_DATE_STRUCT` when requested.
    fn write_date(&mut self, col: usize, val: SqlDate) {
        self.write_temporal(
            col,
            SQL_C_TYPE_DATE,
            || date_parts(&val),
            |parts| SqlDateStruct {
                year: parts.year,
                month: parts.month,
                day: parts.day,
            },
            || ColumnValues::Date(val.clone()),
        );
    }

    /// Writes a `time` directly into `SQL_SS_TIME2_STRUCT` when requested.
    fn write_time(&mut self, col: usize, val: SqlTime) {
        self.write_temporal(
            col,
            SQL_C_SS_TIME2,
            || time_parts(&val),
            |parts| SqlSsTime2Struct {
                hour: parts.hour,
                minute: parts.minute,
                second: parts.second,
                fraction: parts.fraction_ns,
            },
            || ColumnValues::Time(val.clone()),
        );
    }

    /// Delivers legacy `datetime` through the established temporal converter.
    fn write_datetime(&mut self, col: usize, val: SqlDateTime) {
        self.write_value(col, ColumnValues::DateTime(val));
    }

    /// Delivers `smalldatetime` through the established temporal converter.
    fn write_smalldatetime(&mut self, col: usize, val: SqlSmallDateTime) {
        self.write_value(col, ColumnValues::SmallDateTime(val));
    }

    /// Writes `datetime2` directly into `SQL_TIMESTAMP_STRUCT` when requested.
    fn write_datetime2(&mut self, col: usize, val: SqlDateTime2) {
        self.write_temporal(
            col,
            SQL_C_TYPE_TIMESTAMP,
            || datetime2_parts(&val),
            |parts| SqlTimestampStruct {
                year: parts.year,
                month: parts.month,
                day: parts.day,
                hour: parts.hour,
                minute: parts.minute,
                second: parts.second,
                fraction: parts.fraction_ns,
            },
            || ColumnValues::DateTime2(val.clone()),
        );
    }

    /// Writes directly into `SQL_SS_TIMESTAMPOFFSET_STRUCT` when requested.
    fn write_datetimeoffset(&mut self, col: usize, val: SqlDateTimeOffset) {
        self.write_temporal(
            col,
            SQL_C_SS_TIMESTAMPOFFSET,
            || datetimeoffset_parts(&val),
            |parts| SqlSsTimestampoffsetStruct {
                year: parts.year,
                month: parts.month,
                day: parts.day,
                hour: parts.hour,
                minute: parts.minute,
                second: parts.second,
                fraction: parts.fraction_ns,
                timezone_hour: parts.tz_hour,
                timezone_minute: parts.tz_minute,
            },
            || ColumnValues::DateTimeOffset(val.clone()),
        );
    }

    fn write_money(&mut self, col: usize, val: SqlMoney) {
        self.write_number(col, ColumnValues::Money(val));
    }

    fn write_smallmoney(&mut self, col: usize, val: SqlSmallMoney) {
        self.write_number(col, ColumnValues::SmallMoney(val));
    }

    /// Writes a GUID directly in the ODBC `SQLGUID` field layout when requested.
    fn write_uuid(&mut self, col: usize, val: Uuid) {
        let (data1, data2, data3, data4) = val.as_fields();
        self.write_exact(
            col,
            SQL_C_GUID,
            SqlGuid {
                data1,
                data2,
                data3,
                data4: *data4,
            },
            || ColumnValues::Uuid(val),
        );
    }

    /// Delivers XML through the established character conversion path.
    fn write_xml(&mut self, col: usize, val: SqlXml) {
        self.write_value(col, ColumnValues::Xml(val));
    }

    /// Delivers JSON through the established character conversion path.
    fn write_json(&mut self, col: usize, val: SqlJson) {
        self.write_value(col, ColumnValues::Json(val));
    }

    /// Delivers vector data through the established character conversion path.
    fn write_vector(&mut self, col: usize, val: SqlVector) {
        self.write_value(col, ColumnValues::Vector(val));
    }

    /// Bound fetches do not separately expose a `sql_variant` base type.
    fn write_variant_base_type(&mut self, _col: usize, _base: TdsDataType) {}

    /// Row completion is accounted for by the surrounding rowset loop.
    fn end_row(&mut self) {}
}

/// Resolves every `SQL_C_DEFAULT` binding against the current result set's
/// column types.
///
/// Applied to the fetch's snapshot rather than to `StmtState`, so a binding
/// that outlives its result set keeps the placeholder and is resolved again
/// against the next set's metadata.
///
/// The mapping is [`resolve_default_c_type`], shared with `SQLBindParameter` so
/// the driver gives one answer to "what does `SQL_C_DEFAULT` mean". Its two
/// documented deviations from msodbcsql's `Sql2CDefault` therefore apply on the
/// fetch path too. Both were confirmed by probing msodbcsql18, which resolves
/// each to `SQL_C_CHAR`, and both are kept:
///
/// - The wide character types resolve to `SQL_C_WCHAR`. The narrow default is
///   an ANSI-transfer artifact of a driver shipped in both an ANSI and a
///   Unicode build; this driver has only the Unicode one, and its `SQL_C_CHAR`
///   is UTF-8, so following msodbcsql would transcode every wide column by
///   default.
/// - `SQL_GUID` resolves to `SQL_C_GUID`, following the ODBC 3.x
///   default-C-type table. This is the one deviation that also changes the
///   rowset layout, because a fixed-width target takes its stride from the C
///   type rather than from `BufferLength` ([`element_stride`]): 16 bytes per
///   row where msodbcsql delivers the 36-character text form and strides by
///   the caller's slot size. A slot at least `sizeof(SQLGUID)` wide therefore
///   takes the narrower stride and stays inside the application's array; a
///   narrower one is refused outright rather than resolved, see below.
///
/// `SQL_SS_XML` is deliberately not in that list: msodbcsql maps it to
/// `SQL_C_WCHAR` too, so there is no deviation to record, and it is unreachable
/// here for XML because [`odbc_sql_type`] reports it as `SQL_WLONGVARCHAR`.
/// Native JSON also resolves to `SQL_C_WCHAR`, matching both native tables.
///
/// A column whose SQL type has no default is left at `SQL_C_DEFAULT`, which
/// [`deliver_bound`] reports as an unsupported target for any row carrying a
/// value; a NULL row still reports `SQL_NULL_DATA` through the indicator,
/// because nothing needs converting. A binding whose ordinal is past the end of
/// the result set also stays unresolved, but never reaches delivery: the fill
/// loop skips it, matching msodbcsql.
///
/// A `varbinary` / `image` column resolves to `SQL_C_BINARY`, and bound delivery
/// now writes the bytes (AB#47239), truncating with `01004` when the bound buffer
/// is shorter than the value. A CLR UDT resolves to `SQL_C_BINARY` too and is
/// delivered the same way. msodbcsql resolves all three identically.
///
/// A resolved fixed-width target is left unresolved as well when the
/// application declared a `BufferLength` too small to hold it. `BufferLength`
/// is normally ignored for a fixed-width target ([`element_stride`]), which is
/// safe when the application *named* that type and therefore accepted its width
/// contract. A `SQL_C_DEFAULT` binding names nothing, so honouring the C type's
/// width there would write past a slot the application did in fact size — 16
/// bytes into a 4-byte buffer for a `uniqueidentifier` column, where msodbcsql
/// resolves to `SQL_C_CHAR` and stays within `BufferLength`. `BufferLength` 0
/// is exempt: that is the documented idiom for a fixed-width target and carries
/// no width claim to violate.
///
/// The width is `SQL_DESC_OCTET_LENGTH` on the ARD record, which an application
/// can rewrite with `SQLSetDescField` after binding without touching the type.
/// Checking it here rather than at bind time is what keeps the two consistent:
/// the check runs against the same per-fetch snapshot the fill loop uses, so a
/// slot narrowed after the bind is still caught.
fn resolve_default_bindings(
    bindings: &mut [ColumnBinding],
    column_sql_types: &[SqlSmallInt],
    odbc_version: OdbcVersion,
) {
    for binding in bindings {
        if binding.target_type != SQL_C_DEFAULT {
            continue;
        }
        let Some(&sql_type) =
            column_sql_types.get(usize::from(binding.column_number).saturating_sub(1))
        else {
            continue;
        };
        let Some(target_type) = resolve_default_c_type(sql_type, odbc_version) else {
            continue;
        };
        // Zero for a character or binary target, which is sized by the
        // application and needs no check. A vector target checks its own
        // capacity per row (`22027`, as in msodbcsql's conversion); the
        // struct stride still addresses the rowset.
        let fixed_width = element_stride(target_type, 0);
        if target_type != SQL_C_SS_VECTOR
            && fixed_width > 0
            && binding.buffer_length > 0
            && (binding.buffer_length as usize) < fixed_width
        {
            error!(
                column_number = binding.column_number,
                target_type,
                buffer_length = binding.buffer_length,
                fixed_width,
                "SQLFetchScroll: SQL_C_DEFAULT resolved to a fixed-width target wider than the \
                 bound buffer; leaving it unresolved rather than overrunning the slot"
            );
            continue;
        }
        binding.target_type = target_type;
    }
}

fn fetch_scroll_safe(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    fetch_orientation: SqlSmallInt,
    _fetch_offset: SqlLen,
) -> SqlReturn {
    let operation = match stmt.begin_operation() {
        Ok(operation) => operation,
        Err(rc) => return rc,
    };
    let rc = fetch_scroll_operation(statement_handle, stmt, fetch_orientation);
    super::exec_common::finish_operation(operation, stmt, statement_handle, rc)
}

fn fetch_scroll_operation(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    fetch_orientation: SqlSmallInt,
) -> SqlReturn {
    // The declared ODBC version selects the SQL_C_DEFAULT table. It is fixed on
    // the DBC at allocation (see `DbcHandle::odbc_version`), so the read takes
    // no lock and costs nothing to do before validation.
    let odbc_version = stmt.parent_dbc().odbc_version();

    // Under the STMT lock: validate, resolve the effective ARD and claim the
    // statement. The lock is released before any DESC lock (§7.1) and before
    // network I/O. The claim precedes every descriptor read so no rebind or
    // rowset setter (either spelling) can slip in between read and claim.
    let (ard, column_count, trailing_utf16_plp, exhausted, text_output, bindings) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLFetchScroll: stmt mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut stmt_state);

        if fetch_orientation != SQL_FETCH_NEXT {
            error!(
                fetch_orientation,
                "SQLFetchScroll: only SQL_FETCH_NEXT is supported on a forward-only cursor"
            );
            post_diag(&mut stmt_state, ERR_FETCH_TYPE_OUT_OF_RANGE);
            return SQL_ERROR;
        }
        if !stmt_state.has_state(STMT_STATE_CURSOR_OPEN) {
            error!("SQLFetchScroll: no open cursor on this statement");
            post_diag(&mut stmt_state, ERR_INVALID_CURSOR_STATE);
            return SQL_ERROR;
        }
        if stmt_state.error_result {
            post_diag(&mut stmt_state, ERR_INVALID_CURSOR_STATE);
            return SQL_ERROR;
        }
        if stmt_state.has_state(STMT_STATE_FETCH_IN_PROGRESS) {
            error!("SQLFetchScroll: a fetch is already in progress on this statement");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        }

        let ard = stmt_state.effective_ard(stmt);
        stmt_state.set_state(STMT_STATE_FETCH_IN_PROGRESS);
        let trailing_utf16_plp = stmt_state
            .column_metadata
            .last()
            .and_then(|metadata| metadata.plp_encoding())
            == Some(PlpEncoding::Utf16Text);
        (
            ard,
            stmt_state.column_metadata.len(),
            trailing_utf16_plp,
            stmt_state.result_set_exhausted,
            stmt_state.text_output,
            std::mem::take(&mut stmt_state.fetch_bindings),
        )
    };

    // Rows-fetched and row-status pointers live on the IRD header.
    let Some((rows_fetched_ptr, row_status_ptr)) = ird_row_pointers(stmt) else {
        error!("SQLFetchScroll: ird mutex poisoned reading the row pointers");
        release_fetch_claim(stmt, Some("Internal error reading the row status pointers"));
        return SQL_ERROR;
    };

    // One ARD acquisition for the extent, bind type, bind offset and records,
    // so they are mutually consistent. An exhausted cursor needs no records.
    let ard_read = read_ard(stmt, ard, !exhausted, bindings);

    // Checked before the exhausted fast path, as it was when the bind type
    // lived on the statement.
    if let ArdRead::Read(snapshot) = &ard_read
        && snapshot.bind_type != SQL_BIND_BY_COLUMN
    {
        error!(
            row_bind_type = snapshot.bind_type,
            "SQLFetchScroll: row-wise binding is not implemented"
        );
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLFetchScroll: stmt mutex poisoned refusing row-wise binding");
            return SQL_ERROR;
        };
        stmt_state.clear_state(STMT_STATE_FETCH_IN_PROGRESS);
        post_sql_error(
            &mut stmt_state,
            SQLSTATE_HYC00,
            0,
            "Row-wise binding is not yet implemented",
        );
        return SQL_ERROR;
    }

    // A previous fetch already confirmed (possibly via a peek past the last
    // row it delivered) that this cursor has no more rows. The answer is
    // already known and needs no connection access at all — report it even if
    // another statement currently owns the connection.
    if exhausted {
        return finish_exhausted_fetch(stmt, &ard_read, rows_fetched_ptr, row_status_ptr);
    }

    // AB#47437: the ARD is the fill loop's single source of truth, derived
    // fresh from its records every fetch rather than cached, so a
    // descriptor-field bind (`SQLSetDescFieldW`) and a `SQLBindCol` bind are
    // indistinguishable here. An inaccessible or poisoned ARD fails the fetch
    // outright (SQL_ERROR), clearing STMT_STATE_FETCH_IN_PROGRESS so the
    // statement is not left permanently stuck mid-fetch: silently treating it
    // as "nothing bound" would advance the cursor and report success for a
    // rowset the application never actually got the columns it asked for.
    let ArdRead::Read(ArdSnapshot {
        array_size: row_array_size,
        bind_offset_ptr: row_bind_offset_ptr,
        mut bindings,
        ..
    }) = ard_read
    else {
        error!("SQLFetchScroll: failed to access ard; failing the fetch");
        release_fetch_claim(stmt, Some("Internal error reading column bindings"));
        return SQL_ERROR;
    };
    let mut default_columns: Vec<SqlUSmallInt> = Vec::new();
    let mut has_vector_target = false;
    for binding in bindings.iter() {
        if binding.target_type == SQL_C_DEFAULT {
            default_columns.push(binding.column_number);
        }
        has_vector_target |= binding.target_type == SQL_C_SS_VECTOR;
    }
    if !default_columns.is_empty() {
        let Ok(stmt_state) = stmt.inner.lock() else {
            // Clearing the fetch flag or posting a diagnostic requires this poisoned lock.
            error!("SQLFetchScroll: stmt mutex poisoned resolving default bindings");
            return SQL_ERROR;
        };
        let column_sql_types: Vec<SqlSmallInt> = stmt_state
            .column_metadata
            .iter()
            .map(odbc_sql_type)
            .collect();
        resolve_default_bindings(&mut bindings, &column_sql_types, odbc_version);
    }
    let get_data_fetch = row_array_size == 1 && bindings.is_empty();
    let reusable_get_data_row = if get_data_fetch {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLFetchScroll: stmt mutex poisoned taking reusable GetData row");
            return SQL_ERROR;
        };
        stmt_state.spare_get_data_row.take()
    } else {
        None
    };
    let buffer_trailing_utf16_plp = get_data_fetch && trailing_utf16_plp;

    let rc = fill_rowset(
        statement_handle,
        stmt,
        &bindings,
        &default_columns,
        has_vector_target,
        row_array_size,
        column_count,
        rows_fetched_ptr,
        row_status_ptr,
        row_bind_offset_ptr,
        reusable_get_data_row,
        buffer_trailing_utf16_plp,
        text_output,
    );

    // Single clearing point for the guard, so every early return inside the
    // fill loop still releases it.
    if let Ok(mut stmt_state) = stmt.inner.lock() {
        stmt_state.clear_state(STMT_STATE_FETCH_IN_PROGRESS);
        bindings.clear();
        stmt_state.fetch_bindings = bindings;
    }
    debug!(?rc, "SQLFetchScroll returning");
    rc
}

/// The binding checks msodbcsql runs before reading a row (`sqlccurs.cpp:1453`,
/// `:1643-1653`): JSON 07006, vector 07006 and 22027. `Ok(Some(column))` is the
/// first undersized vector column.
///
/// Neither check can fail unless the result has a JSON or vector column or a
/// binding targets `SQL_C_SS_VECTOR` (07006 on any other column type), so
/// both are skipped otherwise.
fn check_restricted_bindings(
    stmt_state: &StmtState,
    bindings: &[ColumnBinding],
    default_columns: &[SqlUSmallInt],
    has_vector_target: bool,
) -> Result<Option<usize>, DiagMsg> {
    debug_assert_eq!(
        stmt_state.result_has_json_or_vector,
        crate::handles::stmt::has_json_or_vector(&stmt_state.column_metadata),
        "column_metadata replaced without refresh_metadata_caches"
    );
    if !stmt_state.result_has_json_or_vector && !has_vector_target {
        return Ok(None);
    }
    if bindings.iter().any(|binding| {
        !matches!(binding.target_type, SQL_C_CHAR | SQL_C_WCHAR | SQL_C_BINARY)
            && stmt_state
                .column_metadata
                .get(usize::from(binding.column_number).saturating_sub(1))
                .is_some_and(|meta| meta.data_type == TdsDataType::Json)
    }) {
        return Err(ERR_RESTRICTED_DATA_TYPE);
    }
    crate::conversion::vector::first_undersized_column(
        &stmt_state.column_metadata,
        bindings,
        default_columns,
    )
}

#[allow(clippy::too_many_arguments)]
fn fill_rowset(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    bindings: &[ColumnBinding],
    default_columns: &[SqlUSmallInt],
    has_vector_target: bool,
    row_array_size: SqlULen,
    column_count: usize,
    rows_fetched_ptr: *mut SqlULen,
    row_status_ptr: *mut SqlUSmallInt,
    row_bind_offset_ptr: *mut SqlULen,
    mut reusable_get_data_row: Option<BufferedGetDataRow>,
    buffer_trailing_utf16_plp: bool,
    text_output: TextOutput,
) -> SqlReturn {
    // The application asked for at most `SQL_ATTR_MAX_ROWS` rows from this
    // result set. Once that many have been returned the cursor stops without
    // pulling another row, matching msodbcsql. The cursor deliberately stays
    // open and the connection stays busy on this statement: the rest of the
    // result set is still on the wire and SQLMoreResults / SQLCloseCursor
    // drain it as usual.
    let (row_budget, first_undersized_vector) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLFetchScroll: stmt mutex poisoned checking SQL_ATTR_MAX_ROWS");
            return SQL_ERROR;
        };
        if stmt_state.max_rows_reached() {
            // Measured: past the cap msodbcsql answers 24000 to both
            // SQL_ATTR_ROW_NUMBER and SQLGetData, exactly as it does at the
            // natural end of a result set, so the previous row has to stop
            // being readable here rather than linger.
            stmt_state.reset_row_stream();
            drop(stmt_state);
            unsafe { write_if_some(rows_fetched_ptr, 0) };
            mark_no_rows(row_status_ptr, 0, row_array_size);
            debug!("SQLFetchScroll: SQL_ATTR_MAX_ROWS reached; returning SQL_NO_DATA");
            return SQL_NO_DATA;
        }
        let first_undersized_vector = match check_restricted_bindings(
            &stmt_state,
            bindings,
            default_columns,
            has_vector_target,
        ) {
            Ok(column) => column,
            Err(diagnostic) => {
                post_diag(&mut stmt_state, diagnostic);
                return SQL_ERROR;
            }
        };
        (
            row_budget(
                stmt_state.max_rows,
                stmt_state.rows_returned,
                row_array_size,
            ),
            first_undersized_vector,
        )
    };
    let bindings = match first_undersized_vector {
        Some(column) => {
            let delivered = bindings
                .iter()
                .take_while(|binding| usize::from(binding.column_number) < column)
                .count();
            &bindings[..delivered]
        }
        None => bindings,
    };

    let dbc = stmt.parent_dbc();

    let mut client = {
        let Ok(mut dbc_state) = dbc.inner.lock() else {
            error!("SQLFetchScroll: dbc mutex poisoned");
            return SQL_ERROR;
        };

        if let Some(busy_stmt) = dbc_state.wire.statement_owner()
            && busy_stmt != statement_handle
        {
            drop(dbc_state);
            if let Ok(mut ss) = stmt.inner.lock() {
                post_diag(&mut ss, ERR_CONNECTION_BUSY);
            }
            return SQL_ERROR;
        }

        if dbc_state.wire.statement_owner().is_none() {
            // Already drained by an earlier fetch; the cursor stays open until
            // it is explicitly closed, so this is SQL_NO_DATA rather than an
            // error. Report a zero-row rowset so the caller sees the count.
            drop(dbc_state);
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLFetchScroll: stmt mutex poisoned resetting drained cursor");
                return SQL_ERROR;
            };
            stmt_state.reset_row_stream();
            drop(stmt_state);
            unsafe { write_if_some(rows_fetched_ptr, 0) };
            mark_no_rows(row_status_ptr, 0, row_array_size);
            debug!("SQLFetchScroll: cursor already drained; returning SQL_NO_DATA");
            return SQL_NO_DATA;
        }

        match dbc_state.wire.claim(
            WireOwner::Statement(statement_handle),
            ClaimPolicy::IdleOrOwn,
        ) {
            Ok(lease) => lease,
            Err(claim_error) => {
                error!(?claim_error, "SQLFetchScroll: connection is not available");
                post_claim_error(dbc_state, stmt, claim_error);
                return SQL_ERROR;
            }
        }
    };

    // A no-row statement result (DDL / DML / PRINT) is positioned with zero
    // columns; there is nothing to fetch, so 24000 matches SQLFetch.
    if column_count == 0 {
        error!("SQLFetchScroll: current result has no columns (no-row statement)");
        dbc.return_lease(client, LeaseReturn::KeepReservation);
        if let Ok(mut ss) = stmt.inner.lock() {
            post_diag(&mut ss, ERR_INVALID_CURSOR_STATE);
        }
        return SQL_ERROR;
    }

    let mut rows_filled: SqlULen = 0;
    let mut worst = RowOutcome::Success;
    let mut fetch_error: Option<TdsError> = None;
    let mut last_column_read = 0usize;
    let mut buffered_get_data_row = None;

    // Snapshot the per-column PLP encodings once. Taking the statement lock
    // inside the fill loop would make a poisoned mutex indistinguishable from a
    // column that simply is not PLP, which would silently downgrade a supported
    // column to "unsupported" and drain it.
    let plp_columns: Vec<Option<PlpColumnInfo>> = if client.current_result_supports_row_into() {
        Vec::new()
    } else {
        let Ok(ss) = stmt.inner.lock() else {
            error!("SQLFetchScroll: stmt mutex poisoned reading column metadata");
            dbc.return_lease(client, LeaseReturn::KeepReservation);
            return SQL_ERROR;
        };
        ss.column_metadata
            .iter()
            .map(|metadata| {
                let wire_encoding = metadata.plp_encoding()?;
                let text_encoding = match wire_encoding {
                    PlpEncoding::Utf16Text => Some(EncodingType::Utf16),
                    PlpEncoding::Utf8Text => Some(EncodingType::Utf8),
                    PlpEncoding::SingleByteText => Some(get_encoding_type(metadata)),
                    PlpEncoding::Binary => None,
                };
                Some(PlpColumnInfo {
                    wire_encoding,
                    text_encoding,
                })
            })
            .collect()
    };
    // Allocate only if a bound PLP value is actually reached. Fixed rowsets,
    // especially row-array size 1, otherwise paid this zero-fill per fetch.
    let mut plp_scratch = None;

    // Read once per fetch, not once per bind, so an application can move the
    // whole rowset between calls by updating the pointed-to value.
    let bind_offset = unsafe { read_bind_offset(row_bind_offset_ptr) };
    let can_write_complete_rows = bindings
        .last()
        .is_some_and(|binding| binding.column_number as usize == column_count)
        && client.current_result_supports_row_into();
    let (can_buffer_get_data_row, buffered_prefix_len) =
        if can_write_complete_rows || row_array_size != 1 || !bindings.is_empty() {
            (false, None)
        } else {
            let can_buffer = client.current_result_supports_row_into();
            let prefix = (!can_buffer)
                .then(|| client.current_result_bufferable_prefix_len())
                .flatten();
            (can_buffer, prefix)
        };

    dispatch_rows(row_budget, || {
        let mut outcome = RowOutcome::Success;
        let mut columns_read = 0usize;
        if can_write_complete_rows {
            let mut writer =
                BoundRowWriter::new(bindings, rows_filled as usize, bind_offset, text_output);
            let result = match client.try_next_buffered_row_into(&mut writer) {
                Ok(BufferedRowPoll::Complete) => Ok(()),
                Ok(BufferedRowPoll::Partial) => {
                    dbc.runtime.block_on(client.finish_row_into(&mut writer))
                }
                Ok(BufferedRowPoll::Exhausted) => return false,
                Ok(BufferedRowPoll::Pending) => {
                    let cursor_poll = client.try_next_row_cursor();
                    match cursor_poll.and_then(|poll| {
                        poll.resolve(|| dbc.runtime.block_on(client.next_row_cursor()))
                    }) {
                        Ok(true) => match client.try_finish_row_into(&mut writer) {
                            Ok(true) => Ok(()),
                            Ok(false) => dbc.runtime.block_on(client.finish_row_into(&mut writer)),
                            Err(error) => Err(error),
                        },
                        Ok(false) => return false,
                        Err(error) => {
                            fetch_error = Some(error);
                            return false;
                        }
                    }
                }
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                fetch_error = Some(error);
                outcome = outcome.merge(RowOutcome::Error(RowIssue::Restricted));
            } else {
                columns_read = writer.last_column_read;
                outcome = outcome.merge(writer.outcome);
            }
        } else if can_buffer_get_data_row {
            let mut writer = BufferedGetDataRow::empty(&mut reusable_get_data_row, column_count);
            let result = match client.try_next_buffered_row_into(&mut writer) {
                Ok(BufferedRowPoll::Complete) => Ok(()),
                Ok(BufferedRowPoll::Partial) => {
                    dbc.runtime.block_on(client.finish_row_into(&mut writer))
                }
                Ok(BufferedRowPoll::Exhausted) => return false,
                Ok(BufferedRowPoll::Pending) => {
                    let cursor_poll = client.try_next_row_cursor();
                    match cursor_poll.and_then(|poll| {
                        poll.resolve(|| dbc.runtime.block_on(client.next_row_cursor()))
                    }) {
                        Ok(true) => match client.try_finish_row_into(&mut writer) {
                            Ok(true) => Ok(()),
                            Ok(false) => dbc.runtime.block_on(client.finish_row_into(&mut writer)),
                            Err(error) => Err(error),
                        },
                        Ok(false) => return false,
                        Err(error) => {
                            fetch_error = Some(error);
                            return false;
                        }
                    }
                }
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                fetch_error = Some(error);
                outcome = RowOutcome::Error(RowIssue::Restricted);
            } else {
                buffered_get_data_row = Some(writer);
                columns_read = column_count;
            }
        } else if let Some(prefix_len) = buffered_prefix_len {
            let mut writer = BufferedGetDataRow::empty(&mut reusable_get_data_row, column_count);
            let mut result = match client.try_next_buffered_row_prefix_into(prefix_len, &mut writer)
            {
                Ok(BufferedRowPoll::Complete) => Ok(()),
                Ok(BufferedRowPoll::Partial) => dbc
                    .runtime
                    .block_on(client.finish_row_prefix_into(prefix_len, &mut writer)),
                Ok(BufferedRowPoll::Exhausted) => return false,
                Ok(BufferedRowPoll::Pending) => {
                    let cursor_poll = client.try_next_row_cursor();
                    match cursor_poll.and_then(|poll| {
                        poll.resolve(|| dbc.runtime.block_on(client.next_row_cursor()))
                    }) {
                        Ok(true) => {
                            match client.try_finish_row_prefix_into(prefix_len, &mut writer) {
                                Ok(true) => Ok(()),
                                Ok(false) => dbc.runtime.block_on(
                                    client.finish_row_prefix_into(prefix_len, &mut writer),
                                ),
                                Err(error) => Err(error),
                            }
                        }
                        Ok(false) => return false,
                        Err(error) => {
                            fetch_error = Some(error);
                            return false;
                        }
                    }
                }
                Err(error) => Err(error),
            };
            let mut buffered_columns = prefix_len;
            if result.is_ok()
                && buffer_trailing_utf16_plp
                && prefix_len.checked_add(1) == Some(column_count)
            {
                let mut payload = [0_u8; 256];
                match client.try_read_row_plp_complete(prefix_len, &mut payload) {
                    Ok(CursorPoll::Ready(Some(chunk))) => {
                        writer.write_string(
                            prefix_len,
                            Cow::Borrowed(&payload[..chunk.read]),
                            EncodingType::Utf16,
                        );
                        buffered_columns = column_count;
                    }
                    Ok(CursorPoll::Ready(None)) => {
                        writer.write_null(prefix_len);
                        buffered_columns = column_count;
                    }
                    Ok(CursorPoll::Pending) => {}
                    Err(error) => result = Err(error),
                }
            }
            writer.defer_from(buffered_columns);
            if let Err(error) = result {
                fetch_error = Some(error);
                outcome = RowOutcome::Error(RowIssue::Restricted);
            } else {
                // msodbcsql materializes fixed columns during fetch while
                // UpdateTxtPtrOnly leaves unbound long data deferred
                // (`sqlccurs.cpp`; consumed later by `sqlcdata.cpp::SQLGetData`).
                buffered_get_data_row = Some(writer);
                columns_read = buffered_columns;
            }
        } else {
            let cursor_poll = client.try_next_row_cursor();
            match cursor_poll
                .and_then(|poll| poll.resolve(|| dbc.runtime.block_on(client.next_row_cursor())))
            {
                Ok(true) => {}
                Ok(false) => return false,
                Err(error) => {
                    fetch_error = Some(error);
                    return false;
                }
            }

            for binding in bindings {
                let column = binding.column_number as usize;
                if column == 0 || column > column_count {
                    // msodbcsql skips a binding whose ordinal is past the end of
                    // this result set and reports nothing -- a binding left over
                    // from a wider one is not an error there, so it is not one
                    // here either.
                    continue;
                }
                let target = column - 1;
                let cursor_poll = client.try_read_row_column(target);
                let pulled = cursor_poll.and_then(|poll| {
                    poll.resolve(|| dbc.runtime.block_on(client.read_row_column(target)))
                });
                columns_read = column;
                let result = match pulled {
                    Ok(CursorColumn::Value { value, .. }) => unsafe {
                        deliver_bound(
                            binding,
                            rows_filled as usize,
                            bind_offset,
                            &value,
                            text_output,
                        )
                    },
                    Ok(CursorColumn::PlpStreaming { .. }) => {
                        let scratch = plp_scratch.get_or_insert_with(|| vec![0u8; PLP_BOUND_CHUNK]);
                        let delivered = unsafe {
                            deliver_bound_plp(
                                &mut client,
                                &dbc.runtime,
                                binding,
                                rows_filled as usize,
                                bind_offset,
                                plp_columns.get(column - 1).copied().flatten(),
                                scratch,
                                text_output,
                            )
                        };
                        match delivered {
                            Ok(outcome) => outcome,
                            Err(e) => {
                                fetch_error = Some(e);
                                RowOutcome::Error(RowIssue::Restricted)
                            }
                        }
                    }
                    // Reading ascending and once per column, neither of these is
                    // reachable; treat them as a row error rather than assuming.
                    Ok(CursorColumn::RowEnded) | Ok(CursorColumn::AlreadyConsumed) => {
                        RowOutcome::Error(RowIssue::Restricted)
                    }
                    Err(e) => {
                        fetch_error = Some(e);
                        RowOutcome::Error(RowIssue::Restricted)
                    }
                };
                outcome = outcome.merge(result);
                if fetch_error.is_some() {
                    break;
                }
            }
        }
        last_column_read = columns_read;
        if first_undersized_vector.is_some() {
            outcome = outcome.merge(RowOutcome::Error(RowIssue::Vector(
                crate::conversion::vector::VectorError::BufferSize,
            )));
        }

        unsafe { write_row_status(row_status_ptr, rows_filled, outcome.status()) };
        worst = worst.merge(outcome);
        rows_filled += 1;

        fetch_error.is_none()
    });

    // msodbcsql stops a rowset at a SQL Server ERROR token: the rows before it
    // are returned and the error is left for the next fetch (measured on
    // 18.7.1.1, block and single-row). Under `BatchErrorMode::Continue` the
    // error ends only this statement's row set, so the batch stays reserved,
    // unless the procedure tail after a DONEINPROC ends it (see
    // `release_busy_if_row_exhausted`). Read before the messages are taken, so
    // any the completion reads are posted with this call.
    let continued_error = fetch_error
        .as_ref()
        .is_some_and(|error| is_continued_statement_error(&client, error));
    let completion =
        continued_error.then(|| dbc.runtime.block_on(client.complete_failed_statement()));
    let batch_continues = matches!(completion, Some(Ok(true)));
    let completion_error = completion.and_then(Result::err);
    // Cancellation stays on the interrupted call rather than being deferred.
    let completion_cancelled =
        matches!(completion_error, Some(TdsError::OperationCancelledError(_)));
    let statement_error =
        matches!(fetch_error, Some(TdsError::SqlServerError { .. })) && !completion_cancelled;
    let defer_error = rows_filled > 0 && statement_error;

    // Zero-row messages stay on the client so the release helper drains them
    // together with anything its own peek consumes, posting the whole set in
    // wire order under one lock. With rows delivered they are taken here and
    // handed to that helper as `preceding` instead, since they came off the
    // wire before it looks. Either way this fetch posts them — the helper now
    // drains regardless of whether the batch can release, so SQLMoreResults
    // never sees them.
    let info_messages = if rows_filled > 0 || fetch_error.is_some() {
        client.take_info_messages()
    } else {
        Vec::new()
    };

    // Hand the connection back before touching the statement, mirroring
    // SQLFetch's lock order. A failed protocol read leaves the connection
    // with no usable cursor, so it stops being busy with this statement
    // outright. Otherwise, release the busy claim the moment the wire is
    // actually idle rather than only once this cursor is explicitly closed
    // (matches msodbcsql's wire-state busy gate; see AB#47508) — safe to
    // check now when either the wire already reported end-of-set (the loop
    // broke via a natural `Ok(false)`, which only happens after
    // `next_row_cursor` has itself drained the previous row, so nothing is
    // left unread to protect), or every column of the row just filled was
    // read, so a peek cannot discard a column a following `SQLGetData`
    // could still legitimately retrieve. A block fetch (`row_array_size !=
    // 1`) never leaves a row positioned for `SQLGetData` regardless (see the
    // mixed-access comment below), so it is always safe to check there.
    let peek_is_safe =
        !client.maybe_has_unread_rows() || row_array_size != 1 || last_column_read == column_count;

    // Each branch reports whether it posted a server message and whether the
    // row diagnostics were actually written, rather than having a later line
    // re-derive which branch was taken or assume the helper's closure ran:
    // desyncing the two would either double-post the row diagnostics or drop
    // them, and nothing would catch it.
    let mut output_rc = Ok(SQL_SUCCESS);
    let (release_has_server_info, row_diags_posted, cancelled, array_failed) =
        if fetch_error.is_some() {
            let lease_return = if batch_continues {
                LeaseReturn::KeepReservation
            } else {
                LeaseReturn::Release
            };
            if !dbc.return_lease(client, lease_return) {
                return SQL_ERROR;
            }
            (false, false, false, false)
        } else if peek_is_safe {
            // Everything the rows produced goes in through the closure rather than
            // being posted below: it all left the wire before anything the release
            // peek finds, and posting it afterward would invert the order
            // SQLGetDiagRec reports it in.
            // msodbcsql leaves a row buffered here for SQLGetData on the wire, so
            // it has not read the set's DONE yet.
            let delivery = if buffered_get_data_row.is_some() {
                RowDelivery::Buffered
            } else if rows_filled > 0 {
                RowDelivery::Read
            } else {
                RowDelivery::None
            };
            let Ok(outcome) =
                release_busy_if_row_exhausted(dbc, stmt, statement_handle, client, delivery, |s| {
                    post_row_diagnostics(s, &info_messages, worst)
                })
            else {
                return SQL_ERROR;
            };
            // msodbcsql reads past a full rowset only once its bound columns are
            // read; unbound rows, like a row left for SQLGetData, leave the
            // outputs to the next fetch (measured on 18.07.0001). A binding
            // past this result's last column is skipped by the fill loop and
            // counts as unbound here too (measured with a column 2 binding left
            // from a wider result).
            let read_the_done = rows_filled < row_budget
                || bindings.iter().any(|binding| {
                    (1..=column_count).contains(&usize::from(binding.column_number))
                });
            if delivery != RowDelivery::Buffered && read_the_done && !outcome.2 {
                output_rc = super::output_params::deliver_pending_output_params(stmt);
            }
            outcome
        } else {
            if !dbc.return_lease(client, LeaseReturn::KeepReservation) {
                return SQL_ERROR;
            }
            (false, false, false, false)
        };

    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("SQLFetchScroll: stmt mutex poisoned recording rowset");
        return SQL_ERROR;
    };

    // Charged even when the rowset ended in an error: the rows before it were
    // still delivered to the application, so they count against the cap.
    stmt_state.rows_returned += rows_filled;

    unsafe { write_if_some(rows_fetched_ptr, rows_filled) };
    mark_no_rows(row_status_ptr, rows_filled, row_array_size);

    if cancelled {
        return SQL_ERROR;
    }
    if let Some(e) = fetch_error {
        error!(%e, "SQLFetchScroll: row fetch failed");
        if defer_error {
            // The row set is over and its error belongs to the next fetch. A
            // failure reading the rest of the statement ended the batch instead
            // and is the one kept, as in `release_busy_if_row_exhausted`.
            stmt_state.result_set_exhausted = true;
            stmt_state.batch_exhausted = !batch_continues;
            stmt_state.pending_fetch_error = Some(completion_error.unwrap_or(e));
        } else if statement_error && completion_error.is_none() {
            // A SQL Server error ends only the row set, so the cursor stays open:
            // the next fetch reports SQL_NO_DATA, and SQLMoreResults reaches the
            // rest of a continued batch (msodbcsql 18.07.0001).
            stmt_state.result_set_exhausted = true;
            stmt_state.batch_exhausted = !batch_continues;
            stmt_state.reset_row_stream();
            post_tds_error_with_info(&mut stmt_state, &e, SQLSTATE_HY000, &info_messages);
            return SQL_ERROR;
        } else {
            // A cancelled read drops the classification with the cursor. A server
            // error keeps it readable, as msodbcsql does.
            let cancelled_read =
                matches!(e, TdsError::OperationCancelledError(_)) || completion_cancelled;
            // The cursor cannot be resumed after a protocol failure, so tear the
            // row stream down rather than leaving it addressable.
            super::close_cursor::reset_cursor_state(&mut stmt_state);
            // Fans a server error out into one diagnostic per record, keeping each
            // SQLSTATE and native error rather than flattening them into HY000.
            post_tds_error_with_info(&mut stmt_state, &e, SQLSTATE_HY000, &info_messages);
            if let Some(completion_error) = &completion_error {
                post_tds_error(&mut stmt_state, completion_error, SQLSTATE_HY000);
            }
            drop(stmt_state);
            if cancelled_read {
                super::ird::clear_ird_classification(stmt);
            }
            return SQL_ERROR;
        }
    }

    let row_has_server_info = if row_diags_posted {
        false
    } else {
        post_row_diagnostics(&mut stmt_state, &info_messages, worst)
    };
    let has_server_info = release_has_server_info || row_has_server_info;

    if rows_filled == 0 {
        stmt_state.reset_row_stream();
        debug!("SQLFetchScroll: end of rowset");
        // A parameter set that completed with an error and no status array to
        // carry it fails the fetch that read its DONE, as msodbcsql's OnDone does.
        return if array_failed || matches!(output_rc, Ok(SQL_ERROR) | Err(())) {
            SQL_ERROR
        } else {
            SQL_NO_DATA
        };
    }

    // Mixed SQLGetData access is only well defined when the rowset holds a
    // single row. With a wider rowset ODBC expects SQLSetPos to nominate the
    // current row first, and that is not implemented, so leave the cursor
    // unpositioned rather than silently handing back the last row of the block.
    if row_array_size == 1 {
        // The cursor is left on the row just read, with the bound columns
        // already consumed, so a following SQLGetData continues from there
        // rather than re-reading a column the fill loop took.
        stmt_state.begin_row();
        if let Some(row) = buffered_get_data_row {
            stmt_state.buffered_get_data_row = Some(row);
        } else {
            stmt_state.current_row_last_col = last_column_read;
        }
    } else {
        stmt_state.reset_row_stream();
    }

    // Report why the rowset was imperfect with the SQLSTATE that value would
    // have produced through SQLGetData, rather than a blanket truncation
    // warning. Per-row detail lives in the row status array. The record itself
    // was already posted by `post_row_diagnostics`, in wire order with the
    // server's own messages; only the return code is decided here.
    // msodbcsql keys the return code on the rowset size, not on how many rows
    // failed: a block fetch demotes a row error to SQL_SUCCESS_WITH_INFO and
    // leaves the detail in the row status array, while a single-row fetch lets
    // the error stand (`sqlccurs.cpp`, gated on dwRowSize > 1).
    // An output conversion follows the same rule as a row issue: msodbcsql
    // returns `22018` as SQL_ERROR from a single-row fetch and demotes it on a
    // block fetch (measured on 18.07.0001).
    let Ok(output_rc) = output_rc else {
        return SQL_ERROR;
    };
    if worst.issue().is_some() || output_rc != SQL_SUCCESS {
        if row_array_size == 1 && (matches!(worst, RowOutcome::Error(_)) || output_rc == SQL_ERROR)
        {
            return SQL_ERROR;
        }
        return SQL_SUCCESS_WITH_INFO;
    }
    if has_server_info {
        return SQL_SUCCESS_WITH_INFO;
    }
    SQL_SUCCESS
}

/// Posts every diagnostic the fill loop itself produced: server INFO messages
/// drained off the client, then the worst per-row conversion issue. Both
/// describe rows that left the wire before any terminal read-ahead, and
/// `SQLGetDiagRec` is ordinal, so they must be recorded before whatever the
/// release peek finds. Returns whether a *server* message was posted — a
/// driver-generated row issue drives the return code separately.
fn post_row_diagnostics(
    stmt_state: &mut StmtState,
    info_messages: &[SqlInfoMessage],
    worst: RowOutcome,
) -> bool {
    let posted = post_tds_info_messages(stmt_state, info_messages);
    if let Some(issue) = worst.issue() {
        issue.post(stmt_state);
    }
    posted
}

/// How many rows this fetch may deliver.
///
/// `SQL_ATTR_MAX_ROWS = 0` is the ODBC default and means unlimited, so the whole
/// rowset is available. Otherwise the cap is a row budget rather than a rowset
/// boundary: measured against msodbcsql, a cap of 5 under a rowset of 4 yields
/// 4 rows and then a *partial* rowset of 1, not two full rowsets or one.
fn row_budget(max_rows: SqlULen, rows_returned: SqlULen, row_array_size: SqlULen) -> SqlULen {
    if max_rows == 0 {
        return row_array_size;
    }
    row_array_size.min(max_rows.saturating_sub(rows_returned))
}

/// Calls `dispatch` for consecutive row slots until the budget is spent or the
/// callback reports that no later row should be attempted.
fn dispatch_rows(row_budget: SqlULen, mut dispatch: impl FnMut() -> bool) {
    for _ in 0..row_budget {
        if !dispatch() {
            break;
        }
    }
}

/// What one ARD acquisition yielded for a fetch.
enum ArdRead {
    Read(ArdSnapshot),
    /// Descriptor access failed — an internal synchronization
    /// failure, which the crate requires be reported as `SQL_ERROR` rather
    /// than absorbed (`.github/instructions/mssql-odbc.instructions.md`,
    /// "No panics").
    Poisoned,
}

/// The ARD header fields and records a fetch consumes, copied out under one
/// DESC lock.
struct ArdSnapshot {
    array_size: SqlULen,
    bind_type: SqlULen,
    bind_offset_ptr: *mut SqlULen,
    /// Empty unless the caller asked for the records.
    bindings: Vec<ColumnBinding>,
}

/// Reads the effective ARD, re-resolving explicit associations under the DBC lock.
fn read_ard(
    stmt: &StmtHandle,
    ard: SqlHandle,
    with_bindings: bool,
    mut bindings: Vec<ColumnBinding>,
) -> ArdRead {
    let Ok(desc) = stmt.access_descriptor(crate::handles::stmt::StatementDescriptor::Ard, ard)
    else {
        return ArdRead::Poisoned;
    };
    let Ok(desc_state) = desc.inner.lock() else {
        return ArdRead::Poisoned;
    };
    if with_bindings {
        ColumnBinding::read_from_ard_state(&desc_state, &mut bindings);
    } else {
        bindings.clear();
    }
    ArdRead::Read(ArdSnapshot {
        array_size: desc_state.header.array_size,
        bind_type: desc_state.header.bind_type,
        bind_offset_ptr: desc_state.header.bind_offset_ptr.cast(),
        bindings,
    })
}

/// The IRD's rows-processed and status pointers; `None` on a poisoned IRD.
/// The IRD lives as long as the statement, so needs no liveness check.
fn ird_row_pointers(stmt: &StmtHandle) -> Option<(*mut SqlULen, *mut SqlUSmallInt)> {
    let ird = unsafe { handle_from_raw::<DescHandle>(stmt.ird) };
    let ird_state = ird.inner.lock().ok()?;
    Some((
        ird_state.header.rows_processed_ptr.cast(),
        ird_state.header.array_status_ptr.cast(),
    ))
}

/// Releases the fetch claim on a failing path, posting `HY000` with `message`.
fn release_fetch_claim(stmt: &StmtHandle, message: Option<&'static str>) {
    if let Ok(mut stmt_state) = stmt.inner.lock() {
        stmt_state.clear_state(STMT_STATE_FETCH_IN_PROGRESS);
        if let Some(message) = message {
            post_sql_error(&mut stmt_state, SQLSTATE_HY000, 0, message);
        }
    }
}

/// Completes a fetch on a cursor already known to be exhausted. Runs with the
/// fetch claim held, so the extent cannot grow under the captured status
/// pointer before the walk.
fn finish_exhausted_fetch(
    stmt: &StmtHandle,
    ard_read: &ArdRead,
    rows_fetched_ptr: *mut SqlULen,
    row_status_ptr: *mut SqlUSmallInt,
) -> SqlReturn {
    let (rc, deferred_array_update) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLFetchScroll: stmt mutex poisoned finishing an exhausted cursor");
            return SQL_ERROR;
        };
        stmt_state.reset_row_stream();
        let deferred_array_update = stmt_state.deferred_array_update.take();
        // That same peek can have found a trailing SQL Server error instead of
        // a clean end of set (see `release_busy_if_row_exhausted`): the call
        // that found it had already committed to delivering its own row
        // successfully, so the diagnostic was deferred here, to the call that
        // would have hit it directly without the peek's read-ahead. A SQL Server
        // error ends only its row set, so the cursor stays open whether or not
        // the batch goes on: msodbcsql answers the next fetch with SQL_NO_DATA,
        // and SQLMoreResults continues (18.07.0001). Nothing can resume after
        // any other failure.
        let rc = if let Some(e) = stmt_state.pending_fetch_error.take() {
            if !matches!(e, TdsError::SqlServerError { .. }) {
                stmt_state.clear_state(STMT_STATE_CURSOR_OPEN);
            }
            post_tds_error(&mut stmt_state, &e, SQLSTATE_HY000);
            SQL_ERROR
        } else {
            SQL_NO_DATA
        };
        (rc, deferred_array_update)
    };
    // Outputs a buffered row left parked are read with the set's DONE here.
    let rc = if rc == SQL_NO_DATA
        && matches!(
            super::output_params::deliver_pending_output_params(stmt),
            Ok(SQL_ERROR) | Err(())
        ) {
        SQL_ERROR
    } else {
        rc
    };
    // msodbcsql reads the set's DONE on this fetch when the previous call left
    // it unread (an unbound row on the wire, or an ERROR token after the row).
    // Measured on 18.6.2.1: a failed set reports `SQL_NO_DATA` with its
    // diagnostic when a status array carries it, `SQL_ERROR` otherwise.
    let rc = if deferred_array_update.is_some()
        && !matches!(
            super::execute::publish_deferred_parameter_array(stmt, deferred_array_update),
            Ok(SQL_SUCCESS | SQL_SUCCESS_WITH_INFO)
        ) {
        SQL_ERROR
    } else {
        rc
    };
    unsafe { write_if_some(rows_fetched_ptr, 0) };
    // An inaccessible descriptor is an internal failure, even on exhaustion.
    // Filling the status array here diverges from msodbcsql, which leaves it
    // untouched (measured, 18.6.2.1). The divergence predates AB#48943 and is
    // confined to this path. Pinned by
    // `exhausted_cursor_fast_path_marks_the_status_array_from_the_ard`.
    let poisoned = matches!(ard_read, ArdRead::Poisoned);
    if !row_status_ptr.is_null()
        && let ArdRead::Read(snapshot) = ard_read
    {
        mark_no_rows(row_status_ptr, 0, snapshot.array_size);
    }
    if poisoned {
        error!("SQLFetchScroll: failed to access ard on an exhausted cursor");
    }
    // Released only after the walk, in the same acquisition that posts any
    // diagnostic: dropping the claim earlier would reopen the window it exists
    // to close. A poisoned statement lock cannot be absorbed here — the claim
    // would stay set and the call would still report `SQL_NO_DATA`, announcing
    // normal completion through an internal synchronization failure.
    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("SQLFetchScroll: stmt mutex poisoned releasing the fetch claim");
        return SQL_ERROR;
    };
    stmt_state.clear_state(STMT_STATE_FETCH_IN_PROGRESS);
    if poisoned {
        post_sql_error(
            &mut stmt_state,
            SQLSTATE_HY000,
            0,
            "Internal error reading the row array size",
        );
        return SQL_ERROR;
    }
    debug!(?rc, "SQLFetchScroll: result set already known exhausted");
    rc
}

/// Writes `SQL_ROW_NOROW` into the unused tail of the row status array.
fn mark_no_rows(row_status_ptr: *mut SqlUSmallInt, from: SqlULen, row_array_size: SqlULen) {
    if row_status_ptr.is_null() {
        return;
    }
    for i in from..row_array_size {
        unsafe { write_row_status(row_status_ptr, i, SQL_ROW_NOROW) };
    }
}

/// # Safety
/// `row_status_ptr` must be null or valid for `row_array_size` elements.
unsafe fn write_row_status(row_status_ptr: *mut SqlUSmallInt, row: SqlULen, status: SqlUSmallInt) {
    if row_status_ptr.is_null() {
        return;
    }
    unsafe { row_status_ptr.add(row).write_unaligned(status) };
}

/// Byte stride between consecutive elements of a column-wise bound array.
///
/// ODBC ignores `BufferLength` for a fixed-width target — an application may
/// legitimately pass anything, including 0 — so the stride there comes from the
/// C type. Only the character and binary targets are sized by the application.
///
/// Called with `buffer_length` 0 it reads as "the width this C type writes, or
/// 0 if the application sizes it", which is how both `SQL_C_DEFAULT` resolvers
/// test a resolved fixed-width target against the caller's declared slot.
pub(crate) fn element_stride(target_type: SqlSmallInt, buffer_length: SqlLen) -> usize {
    match target_type {
        SQL_C_BIT | SQL_C_TINYINT | SQL_C_STINYINT | SQL_C_UTINYINT => 1,
        SQL_C_SSHORT | SQL_C_USHORT => 2,
        SQL_C_SLONG | SQL_C_ULONG | SQL_C_FLOAT => 4,
        SQL_C_SBIGINT | SQL_C_UBIGINT | SQL_C_DOUBLE => 8,
        SQL_C_GUID => 16,
        SQL_C_TYPE_DATE | SQL_C_TYPE_TIME => 6,
        SQL_C_TYPE_TIMESTAMP => 16,
        SQL_C_SS_TIME2 => 12,
        SQL_C_SS_TIMESTAMPOFFSET => 20,
        SQL_C_SS_VECTOR => size_of::<crate::api::odbc_types::SqlSsVectorLayout>(),
        // Character and binary: the application sizes the slot.
        _ => buffer_length.max(0) as usize,
    }
}

/// Current value of `SQL_ATTR_ROW_BIND_OFFSET_PTR`, in bytes.
///
/// Read unaligned: the offset displaces application pointers by an arbitrary
/// byte count, so nothing guarantees the result is aligned for `SqlULen`, and a
/// misaligned `read` is UB in Rust on every target rather than merely slow.
///
/// # Safety
/// `ptr` must be null or point to a readable `SqlULen`.
unsafe fn read_bind_offset(ptr: *mut SqlULen) -> usize {
    if ptr.is_null() {
        return 0;
    }
    unsafe { ptr.read_unaligned() }
}

/// Wire read size when draining a bound PLP column. Bounds peak memory: the
/// value itself is never materialized, only one chunk at a time.
const PLP_BOUND_CHUNK: usize = 8 * 1024;

/// Typed conversion needs the complete text literal. Numeric, GUID, and
/// datetime literals are tiny in practice, so cap that exceptional allocation
/// rather than letting an arbitrary MAX value exhaust the application process.
const PLP_TYPED_MATERIALIZE_LIMIT: usize = 1024 * 1024;

pub(crate) fn typed_plp_chunk_fits(current: usize, chunk: usize, known_total: Option<u64>) -> bool {
    known_total.is_none_or(|total| total <= PLP_TYPED_MATERIALIZE_LIMIT as u64)
        && current
            .checked_add(chunk)
            .is_some_and(|total| total <= PLP_TYPED_MATERIALIZE_LIMIT)
}

/// The length a bound PLP delivery reports on `SQL_DESC_OCTET_LENGTH_PTR`.
///
/// Extracted so the rule can be tested without a live server: it was derived by
/// probing msodbcsql, and all four of its cases are pinned in unit tests below.
fn plp_indicator(
    produced_bytes: usize,
    truncated: bool,
    transcoded: bool,
    wire_total: Option<u64>,
) -> SqlLen {
    if !truncated {
        // Everything arrived, so the produced length is exact whatever the
        // encoding did.
        produced_bytes as SqlLen
    } else if transcoded {
        // Transcoding makes the wire byte count the wrong unit, and the
        // delivered count is not the total. msodbcsql reports SQL_NO_TOTAL here
        // for the same reason.
        SQL_NO_TOTAL
    } else {
        wire_total.map_or(SQL_NO_TOTAL, |t| t as SqlLen)
    }
}

fn trim_partial_utf8(bytes: &mut Vec<u8>) {
    if let Err(error) = std::str::from_utf8(bytes)
        && error.error_len().is_none()
    {
        bytes.truncate(error.valid_up_to());
    }
}

fn client_text_outcome(truncated: bool, loss: bool) -> RowOutcome {
    match (truncated, loss) {
        (true, true) => RowOutcome::Info(RowIssue::StringTruncated)
            .merge(RowOutcome::Info(RowIssue::CodePageLoss)),
        (true, false) => RowOutcome::Info(RowIssue::StringTruncated),
        // msodbcsql's sqlcdata.h success exit bypasses the warning poster,
        // even when WARN_ON_CP_ERROR is enabled and conversion was lossy.
        (false, _) => RowOutcome::Success,
    }
}

fn client_hex_pair_width(text_output: TextOutput) -> Result<usize, ConvError> {
    let width = text_output.encoding.encode("00")?.bytes.len();
    if width == 0 {
        Err(ConvError::Internal)
    } else {
        Ok(width)
    }
}

fn whole_pair_capacity(capacity: usize, pair_width: usize) -> usize {
    capacity / pair_width * pair_width
}

/// # Safety
/// `slot` is null or writable for `capacity` bytes, and `length` is null or
/// writable for one `SqlLen`.
unsafe fn deliver_client_text(
    slot: *mut u8,
    length: *mut SqlLen,
    capacity: usize,
    text: &str,
    text_output: TextOutput,
) -> RowOutcome {
    let encoded = match text_output.encoding.encode(text) {
        Ok(encoded) => encoded,
        Err(diag) => return typed_conv_outcome(Err(diag)),
    };
    let payload_capacity = if slot.is_null() {
        0
    } else {
        capacity.saturating_sub(1)
    };
    let take = match text_output
        .encoding
        .prefix_len(&encoded.bytes, payload_capacity)
    {
        Ok(take) => take,
        Err(diag) => return typed_conv_outcome(Err(diag)),
    };
    let truncated = take < encoded.bytes.len();
    let loss = if text_output.warn_on_loss && encoded.had_loss {
        if truncated {
            match text_output.range_has_loss(text, 0, take) {
                Ok(loss) => loss,
                Err(diag) => return typed_conv_outcome(Err(diag)),
            }
        } else {
            true
        }
    } else {
        false
    };
    unsafe {
        write_if_some(
            length,
            SqlLen::try_from(encoded.bytes.len()).unwrap_or(SqlLen::MAX),
        );
        if !slot.is_null() && capacity > 0 {
            std::ptr::copy_nonoverlapping(encoded.bytes.as_ptr(), slot, take);
            slot.add(take).write(0);
        }
    }
    client_text_outcome(truncated, loss)
}

/// Clears a stale `SQL_NULL_DATA` a split indicator pointer could still be
/// holding from an earlier NULL row, before non-NULL data is delivered to
/// independent length/indicator pointers — otherwise a later non-NULL row
/// reusing the same bound array reads back as NULL, since nothing else ever
/// writes to `indicator` once it stops aliasing `octet_length`. A no-op when
/// the two pointers alias (the common `SQLBindCol` case, and when there is no
/// indicator at all): the length write below lands on the same location
/// there, so nothing stale can survive either way.
///
/// # Safety
/// `indicator` must be null, equal to `octet_length`, or writable for one
/// `SqlLen`.
unsafe fn clear_stale_null_indicator(indicator: *mut SqlLen, octet_length: *mut SqlLen) {
    if !indicator.is_null() && indicator != octet_length {
        unsafe { write_if_some(indicator, 0) };
    }
}

/// Displaces a bound `SQL_DESC_INDICATOR_PTR` / `SQL_DESC_OCTET_LENGTH_PTR`
/// base pointer by `bind_offset` (bytes, from `SQL_ATTR_ROW_BIND_OFFSET_PTR`)
/// and `row_index` (elements), or returns null if the base itself is null.
/// Every delivery function resolves both pointers through this so they stay
/// in lock step; only the two fields' *meaning* differs (NULL status vs.
/// returned length), never how their address is computed.
///
/// # Safety
/// `ptr`, once displaced, must be null or writable for one `SqlLen`.
unsafe fn displaced_len_ptr(ptr: *mut SqlLen, bind_offset: usize, row_index: usize) -> *mut SqlLen {
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        (ptr as *mut u8)
            .add(bind_offset)
            .cast::<SqlLen>()
            .add(row_index)
    }
}

/// Drains an active PLP (max/LOB) stream into a bound column's fixed buffer.
///
/// Unlike `SQLGetData`, which hands back one chunk per call and lets the caller
/// come back for more, a bound column is filled once: everything past the
/// buffer is discarded, but still read off the wire so the row stays in sync.
/// Only one chunk is held at a time, and once the buffer is full the remaining
/// chunks are read but not decoded, so an oversized LOB costs the wire read
/// rather than the value.
///
/// Truncation does not split a valid character. Wide-to-wide delivery preserves
/// malformed units, trimming only a real surrogate pair at the boundary
/// (`GetColDataSurrogateSafe` in msodbcsql).
///
/// # Safety
/// Same contract as `deliver_bound`.
#[allow(clippy::too_many_arguments)]
unsafe fn deliver_bound_plp(
    client: &mut mssql_tds::connection::tds_client::TdsClient,
    runtime: &tokio::runtime::Runtime,
    binding: &ColumnBinding,
    row_index: usize,
    bind_offset: usize,
    column_info: Option<PlpColumnInfo>,
    scratch: &mut [u8],
    text_output: TextOutput,
) -> Result<RowOutcome, TdsError> {
    // Unreachable today, kept as a guard rather than an `unreachable!()`.
    // The PLP snapshot is skipped only when every column is non-PLP, so
    // `CursorColumn::PlpStreaming` cannot reach this function on that path.
    // Otherwise `plp_columns` snapshots the statement's COLMETADATA and the
    // lookup is in range. Both the cursor and `plp_encoding` use `is_plp()`, and
    // `plp_encoding` maps every PLP type to `Some` -- new ones included, via its
    // catch-all to `Binary`. So the two cannot disagree unless a future type
    // makes PLP-ness visible only in the wire framing and not in TYPE_INFO.
    // Draining keeps the row synchronized if that day comes; a panic would take
    // the application down for a column it could simply refuse.
    let Some(column_info) = column_info else {
        drain_plp_to_end(client, runtime, scratch)?;
        return Ok(RowOutcome::Error(RowIssue::Unsupported));
    };

    if is_typed_c_target(binding.target_type) {
        let Some(text_encoding) = column_info.text_encoding else {
            drain_plp_to_end(client, runtime, scratch)?;
            return Ok(RowOutcome::Error(RowIssue::Unsupported));
        };
        let mut bytes = Vec::new();
        let mut materializing = true;
        loop {
            let chunk = read_plp_chunk(client, runtime, scratch)?;
            if materializing {
                materializing = typed_plp_chunk_fits(bytes.len(), chunk.read, chunk.known_total)
                    && bytes.try_reserve(chunk.read).is_ok();
                if materializing {
                    bytes.extend_from_slice(&scratch[..chunk.read]);
                }
            }
            if chunk.reached_end {
                break;
            }
        }
        if !materializing {
            return Ok(RowOutcome::Error(RowIssue::Unsupported));
        }
        return Ok(unsafe {
            deliver_bound(
                binding,
                row_index,
                bind_offset,
                &ColumnValues::String(SqlString::new(bytes, text_encoding)),
                text_output,
            )
        });
    }

    if binding.target_type == SQL_C_CHAR
        && !text_output.encoding.is_utf8()
        && (column_info.text_encoding.is_some() || !text_output.encoding.is_ascii_compatible())
    {
        return unsafe {
            deliver_bound_client_plp(
                client,
                runtime,
                binding,
                row_index,
                bind_offset,
                column_info,
                scratch,
                text_output,
            )
        };
    }

    let stride = element_stride(binding.target_type, binding.buffer_length);
    // Independent of the indicator per the ODBC "Deferred Fields" spec: see
    // `deliver_bound`'s comment on `octet_length`. This value is never NULL
    // (that path never reaches a bound PLP delivery), so the produced length
    // always belongs on `octet_length`, not `indicator`.
    let indicator = unsafe { displaced_len_ptr(binding.strlen_or_ind_ptr, bind_offset, row_index) };
    let octet_length =
        unsafe { displaced_len_ptr(binding.octet_length_ptr, bind_offset, row_index) };
    let slot =
        unsafe { (binding.target_value_ptr as *mut u8).add(bind_offset + row_index * stride) };

    // Same pairings SQLGetData supports, binary included (AB#47239).
    let target = binding.target_type;
    let encoding = column_info.wire_encoding;
    let widen_narrow_to_utf16 = target == SQL_C_WCHAR
        && matches!(
            encoding,
            PlpEncoding::SingleByteText | PlpEncoding::Utf8Text
        );
    let narrow_wire_encoding = column_info
        .text_encoding
        .and_then(|encoding| encoding.resolved_encoding());
    // Non-UTF-8 client text was routed above. Keep this UTF-8 path's conversion
    // and length-accounting rules unchanged (AB#47566).
    let transcode_narrow_to_utf8 = target == SQL_C_CHAR
        && matches!(encoding, PlpEncoding::SingleByteText)
        && narrow_wire_encoding.is_some_and(|encoding| encoding != encoding_rs::UTF_8.into());
    let mut narrow_decoder = if widen_narrow_to_utf16 || transcode_narrow_to_utf8 {
        narrow_wire_encoding.map(|encoding| encoding.new_decoder_without_bom_handling())
    } else {
        None
    };
    let mut narrow_decoder_finalized = false;
    let compatible = matches!(
        (target, encoding),
        (SQL_C_WCHAR, PlpEncoding::Utf16Text)
            | (SQL_C_CHAR, PlpEncoding::SingleByteText)
            | (SQL_C_CHAR, PlpEncoding::Utf8Text)
            | (SQL_C_CHAR, PlpEncoding::Utf16Text)
            // Binary delivers the wire bytes whatever the column holds.
            | (SQL_C_BINARY, _)
            // A binary column read as characters is rendered as hex (AB#47240),
            // on this path as well as SQLGetData's, so delivery does not depend
            // on whether the value was small enough to arrive buffered.
            | (SQL_C_CHAR | SQL_C_WCHAR, PlpEncoding::Binary)
    ) || narrow_decoder.is_some();
    if !compatible {
        // The stream still has to be consumed, or the next column decodes from
        // the middle of this value. A failure here is the caller's problem, not
        // this column's: it leaves the cursor mid-LOB.
        drain_plp_to_end(client, runtime, scratch)?;
        return Ok(RowOutcome::Error(RowIssue::Unsupported));
    }
    unsafe { clear_stale_null_indicator(indicator, octet_length) };

    let transcode_utf16_to_utf8 =
        target == SQL_C_CHAR && matches!(encoding, PlpEncoding::Utf16Text);
    // Wire bytes that are already UTF-8 and are delivered by a verbatim copy:
    // `json`, and a `SingleByteText` column whose collation is UTF-8, which the
    // transcode branch deliberately skips for exactly that reason. Both can
    // truncate mid-sequence at the slot boundary, so both need the partial tail
    // trimmed -- treating them as equivalent here is what makes the "already in
    // the target encoding" claim above actually hold. Binary is excluded: it is
    // not text, and a binary caller asked for the bytes verbatim.
    let verbatim_utf8_text = target != SQL_C_BINARY
        && !transcode_narrow_to_utf8
        && match encoding {
            PlpEncoding::Utf8Text => true,
            PlpEncoding::SingleByteText => narrow_wire_encoding == Some(encoding_rs::UTF_8.into()),
            _ => false,
        };
    // CHAR->CHAR has separate conversion-aware accounting below; only
    // cross-width truncation unconditionally reports SQL_NO_TOTAL.
    let transcode = transcode_utf16_to_utf8 || widen_narrow_to_utf16;
    let buf_elements = char_buf_elements(target, stride);
    let hex_stream =
        matches!(encoding, PlpEncoding::Binary) && (target == SQL_C_CHAR || target == SQL_C_WCHAR);
    // Room for the payload. Character targets always write a terminator; binary
    // is not a string, so the whole slot is payload.
    let capacity_elements = if target == SQL_C_BINARY {
        stride
    } else {
        buf_elements.saturating_sub(1)
    };

    let mut out_bytes: Vec<u8> = Vec::new();
    let mut out_units: Vec<u16> = Vec::new();
    let mut decoded_units: Vec<u16> = Vec::new();
    let mut decoded_utf8: Vec<u8> = Vec::new();
    let mut pending_byte: Option<u8> = None;
    let mut pending_high_surrogate: Option<u16> = None;
    let mut truncated = false;
    let mut wire_total: Option<u64>;
    let mut converted_bytes = 0_usize;
    let mut converted_wire_read = 0;

    loop {
        let read_limit = if transcode_narrow_to_utf8 && !truncated {
            capacity_elements
                .saturating_sub(out_bytes.len())
                .max(1)
                .min(scratch.len())
        } else {
            scratch.len()
        };
        let chunk = read_plp_chunk(client, runtime, &mut scratch[..read_limit])?;
        wire_total = chunk.known_total;

        if truncated {
            if chunk.reached_end {
                break;
            }
            continue;
        }

        // Binary hex expansion and SingleByteText transcoding are mutually exclusive.
        if hex_stream {
            for b in &scratch[..chunk.read] {
                let filled = if target == SQL_C_WCHAR {
                    out_units.len()
                } else {
                    out_bytes.len()
                };
                // Append both hex digits or leave the trailing slot unused.
                if filled + 2 > capacity_elements {
                    truncated = true;
                    break;
                }
                let hex = crate::api::get_data::hex_pair(*b);
                if target == SQL_C_WCHAR {
                    out_units.extend(hex.iter().map(|c| u16::from(*c)));
                } else {
                    out_bytes.extend_from_slice(&hex);
                }
            }
        } else if transcode_narrow_to_utf8 {
            // Codepage text into a UTF-8 SQL_C_CHAR slot. The decoder carries a
            // multi-byte sequence split across a PLP chunk boundary; unlike the
            // streaming SQLGetData path there is no continuation call, so the
            // slot either takes the whole value or reports truncation.
            // Cannot fire today: `transcode_narrow_to_utf8` requires
            // `narrow_wire_encoding` to be `Some`, which is exactly when the
            // decoder above is built. Kept as a drain-and-refuse rather than an
            // `unreachable!()` because a panic here would cross the FFI
            // boundary, which is UB.
            let Some(decoder) = narrow_decoder.as_mut() else {
                drain_plp_to_end(client, runtime, scratch)?;
                return Ok(RowOutcome::Error(RowIssue::Unsupported));
            };
            decoded_utf8.clear();
            // This bound-only decoder is finalized exactly once, including
            // when the PLP terminator arrives separately from the final bytes.
            decode_narrow_into_pending(
                decoder,
                &mut decoded_utf8,
                &scratch[..chunk.read],
                chunk.reached_end,
            );
            converted_bytes = converted_bytes.saturating_add(decoded_utf8.len());
            converted_wire_read = chunk.total_read;
            // Whole characters only: a partial UTF-8 sequence left in the
            // caller's buffer would not decode.
            for ch in String::from_utf8_lossy(&decoded_utf8).chars() {
                let need = ch.len_utf8();
                if out_bytes.len() + need <= capacity_elements {
                    let mut enc = [0u8; 4];
                    out_bytes.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
                } else {
                    truncated = true;
                    break;
                }
            }
            if truncated && !chunk.reached_end {
                // Finalize without replacement before abandoning the decoder.
                // A trailing partial character is still unconverted source, not
                // lost input or a synthetic U+FFFD. Malformed's two lengths count
                // that sequence plus any source buffered after it (e.g. GB18030).
                decoded_utf8.resize(decoder.max_utf8_buffer_length(0).unwrap_or(16), 0);
                let (result, read, written) =
                    decoder.decode_to_utf8_without_replacement(&[], &mut decoded_utf8, true);
                debug_assert_eq!(read, 0);
                debug_assert_ne!(result, encoding_rs::DecoderResult::OutputFull);
                converted_bytes = converted_bytes.saturating_add(written);
                if let encoding_rs::DecoderResult::Malformed(length, after) = result {
                    converted_wire_read = converted_wire_read
                        .saturating_sub(usize::from(length) + usize::from(after));
                }
            }
        } else if let Some(decoder) = narrow_decoder.as_mut() {
            decoded_units.clear();
            widen_into_pending(
                decoder,
                &mut narrow_decoder_finalized,
                &mut decoded_units,
                &scratch[..chunk.read],
                chunk.reached_end,
                usize::MAX,
            );
            let remaining = capacity_elements.saturating_sub(out_units.len());
            let mut emit = remaining.min(decoded_units.len());
            if emit > 0
                && emit < decoded_units.len()
                && is_surrogate_pair(decoded_units[emit - 1], decoded_units[emit])
            {
                emit -= 1;
            }
            out_units.extend_from_slice(&decoded_units[..emit]);
            if emit < decoded_units.len() {
                truncated = true;
            }
        } else if target == SQL_C_WCHAR {
            // Whole code units only; an odd tail is carried to the next chunk.
            let mut bytes = Vec::with_capacity(chunk.read + 1);
            if let Some(b) = pending_byte.take() {
                bytes.push(b);
            }
            bytes.extend_from_slice(&scratch[..chunk.read]);
            let even = bytes.len() & !1;
            if even != bytes.len() {
                pending_byte = Some(bytes[even]);
            }
            for pair in bytes[..even].as_chunks::<2>().0 {
                let unit = u16::from_le_bytes(*pair);
                if out_units.len() < capacity_elements {
                    out_units.push(unit);
                } else {
                    // Look at the first unit that does not fit, even across
                    // chunks: an isolated high surrogate must not be dropped.
                    if out_units
                        .last()
                        .is_some_and(|&last| is_surrogate_pair(last, unit))
                    {
                        out_units.pop();
                    }
                    truncated = true;
                    break;
                }
            }
        } else if transcode_utf16_to_utf8 {
            let utf8 = utf16le_chunk_to_utf8(
                &scratch[..chunk.read],
                chunk.reached_end,
                &mut pending_byte,
                &mut pending_high_surrogate,
            );
            // Whole characters only: a partial UTF-8 sequence in the caller's
            // buffer would not decode.
            for ch in utf8.chars() {
                let need = ch.len_utf8();
                if out_bytes.len() + need <= capacity_elements {
                    let mut enc = [0u8; 4];
                    out_bytes.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
                } else {
                    truncated = true;
                    break;
                }
            }
        } else if verbatim_utf8_text {
            // Binary is excluded from `verbatim_utf8_text`: `trim_partial_utf8`
            // would drop a truncated tail that a binary caller asked for
            // verbatim.
            for b in &scratch[..chunk.read] {
                if out_bytes.len() < capacity_elements {
                    out_bytes.push(*b);
                } else {
                    truncated = true;
                    trim_partial_utf8(&mut out_bytes);
                    break;
                }
            }
        } else {
            for b in &scratch[..chunk.read] {
                if out_bytes.len() < capacity_elements {
                    out_bytes.push(*b);
                } else {
                    truncated = true;
                    break;
                }
            }
        }

        if chunk.reached_end {
            break;
        }
    }

    let produced_bytes = if target == SQL_C_WCHAR {
        out_units.len() * std::mem::size_of::<SqlWChar>()
    } else {
        out_bytes.len()
    };
    // Two characters per wire byte, and twice that again in bytes for a wide
    // target, so the reported total has to be scaled to match.
    let hex_scale: u64 = if !hex_stream {
        1
    } else if target == SQL_C_WCHAR {
        2 * std::mem::size_of::<SqlWChar>() as u64
    } else {
        2
    };
    unsafe {
        write_if_some(
            octet_length,
            if truncated && transcode_narrow_to_utf8 {
                converted_narrow_indicator(wire_total, converted_wire_read, converted_bytes)
            } else {
                plp_indicator(
                    produced_bytes,
                    truncated,
                    transcode,
                    wire_total.map(|t| t.saturating_mul(hex_scale)),
                )
            },
        )
    };

    if target == SQL_C_WCHAR {
        unsafe { copy_with_nul(slot as *mut SqlWChar, buf_elements, &out_units) };
    } else if target == SQL_C_BINARY {
        // No terminator: the accumulator was already capped at the slot size.
        if !out_bytes.is_empty() {
            unsafe { std::ptr::copy_nonoverlapping(out_bytes.as_ptr(), slot, out_bytes.len()) };
        }
    } else {
        unsafe { copy_with_nul(slot, buf_elements, &out_bytes) };
    }

    Ok(if truncated {
        RowOutcome::Info(RowIssue::StringTruncated)
    } else {
        RowOutcome::Success
    })
}

/// Streams through Unicode into the client code page, retaining a source
/// decoder across chunks. Once a complete target character cannot fit, the
/// remaining stream is drained without conversion. Memory is bounded by the
/// scratch chunk, not the LOB or the size of the application's buffer.
///
/// # Safety
/// Same bound-buffer contract as [`deliver_bound_plp`].
#[allow(clippy::too_many_arguments)]
unsafe fn deliver_bound_client_plp(
    client: &mut mssql_tds::connection::tds_client::TdsClient,
    runtime: &tokio::runtime::Runtime,
    binding: &ColumnBinding,
    row_index: usize,
    bind_offset: usize,
    column_info: PlpColumnInfo,
    scratch: &mut [u8],
    text_output: TextOutput,
) -> Result<RowOutcome, TdsError> {
    let mut decoder = match column_info.text_encoding {
        Some(encoding) => match encoding.resolved_encoding() {
            Some(encoding) => Some(encoding.new_decoder_without_bom_handling()),
            None => {
                drain_plp_to_end(client, runtime, scratch)?;
                return Ok(RowOutcome::Error(RowIssue::Unsupported));
            }
        },
        None => None,
    };
    let stride = element_stride(binding.target_type, binding.buffer_length);
    let slot = if binding.target_value_ptr.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe {
            binding
                .target_value_ptr
                .cast::<u8>()
                .add(bind_offset + row_index * stride)
        }
    };
    let indicator = unsafe { displaced_len_ptr(binding.strlen_or_ind_ptr, bind_offset, row_index) };
    let length = unsafe { displaced_len_ptr(binding.octet_length_ptr, bind_offset, row_index) };
    let capacity = if slot.is_null() {
        0
    } else {
        stride.saturating_sub(1)
    };
    let hex_pair_width = if decoder.is_none() {
        match client_hex_pair_width(text_output) {
            Ok(width) => Some(width),
            Err(diag) => {
                drain_plp_to_end(client, runtime, scratch)?;
                return Ok(typed_conv_outcome(Err(diag)));
            }
        }
    } else {
        None
    };
    let capacity = hex_pair_width.map_or(capacity, |width| whole_pair_capacity(capacity, width));
    let mut decoded = Vec::new();
    let mut produced = 0_usize;
    let mut truncated = false;
    let mut loss = false;
    let mut conversion_error = None;
    let mut wire_total: Option<u64>;
    let narrow_source = matches!(
        column_info.wire_encoding,
        PlpEncoding::SingleByteText | PlpEncoding::Utf8Text
    );
    let mut converted_bytes = 0_usize;
    let mut converted_wire_read = 0_usize;

    loop {
        let read_limit = if narrow_source && !truncated {
            capacity.saturating_sub(produced).max(1).min(scratch.len())
        } else {
            scratch.len()
        };
        let chunk = read_plp_chunk(client, runtime, &mut scratch[..read_limit])?;
        wire_total = chunk.known_total;
        if !truncated && conversion_error.is_none() {
            decoded.clear();
            if let Some(decoder) = decoder.as_mut() {
                decode_narrow_into_pending(
                    decoder,
                    &mut decoded,
                    &scratch[..chunk.read],
                    chunk.reached_end,
                );
            } else {
                for byte in &scratch[..chunk.read] {
                    decoded.extend_from_slice(&crate::api::get_data::hex_pair(*byte));
                }
            }
            let converted = (|| -> Result<(), ConvError> {
                let text =
                    std::str::from_utf8(&decoded).map_err(|_| ConvError::InvalidCharacterValue)?;
                let encoded = text_output.encoding.encode(text)?;
                converted_bytes = converted_bytes.saturating_add(encoded.bytes.len());
                converted_wire_read = chunk.total_read;
                let take = text_output
                    .encoding
                    .prefix_len(&encoded.bytes, capacity.saturating_sub(produced))?;
                truncated = take < encoded.bytes.len();
                if text_output.warn_on_loss && encoded.had_loss {
                    loss |= if truncated {
                        text_output.range_has_loss(text, 0, take)?
                    } else {
                        true
                    };
                }
                if take > 0 {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            encoded.bytes.as_ptr(),
                            slot.add(produced),
                            take,
                        )
                    };
                }
                produced += take;
                Ok(())
            })();
            if let Err(diag) = converted {
                conversion_error = Some(typed_conv_outcome(Err(diag)));
            }
            if narrow_source
                && truncated
                && !chunk.reached_end
                && let Some(decoder) = decoder.as_mut()
            {
                decoded.resize(decoder.max_utf8_buffer_length(0).unwrap_or(16), 0);
                let (result, _, written) =
                    decoder.decode_to_utf8_without_replacement(&[], &mut decoded, true);
                if let encoding_rs::DecoderResult::Malformed(length, after) = result {
                    converted_wire_read = converted_wire_read
                        .saturating_sub(usize::from(length) + usize::from(after));
                }
                if written != 0 {
                    let converted = std::str::from_utf8(&decoded[..written])
                        .map_err(|_| ConvError::InvalidCharacterValue)
                        .and_then(|text| text_output.encoding.encode(text));
                    match converted {
                        Ok(encoded) => {
                            converted_bytes = converted_bytes.saturating_add(encoded.bytes.len());
                        }
                        Err(diag) => conversion_error = Some(typed_conv_outcome(Err(diag))),
                    }
                }
            }
        }
        if chunk.reached_end {
            break;
        }
    }
    if let Some(error) = conversion_error {
        return Ok(error);
    }
    unsafe {
        clear_stale_null_indicator(indicator, length);
        write_if_some(
            length,
            if let Some(width) = hex_pair_width {
                plp_indicator(
                    produced,
                    truncated,
                    false,
                    wire_total.and_then(|total| total.checked_mul(width as u64)),
                )
            } else if truncated && narrow_source {
                converted_narrow_indicator(wire_total, converted_wire_read, converted_bytes)
            } else if truncated {
                SQL_NO_TOTAL
            } else {
                SqlLen::try_from(produced).unwrap_or(SqlLen::MAX)
            },
        );
        if !slot.is_null() && stride > 0 {
            slot.add(produced).write(0);
        }
    }
    Ok(client_text_outcome(truncated, loss))
}

/// [`TdsClient::read_active_plp_chunk`], served from the read buffer when the
/// whole chunk is already there, so a buffered chunk does not pay a runtime
/// entry. `Pending` consumes nothing and both paths fill `out` to the same
/// boundary, so the application sees identical chunks either way.
///
/// [`TdsClient::read_active_plp_chunk`]: mssql_tds::connection::tds_client::TdsClient::read_active_plp_chunk
fn read_plp_chunk(
    client: &mut mssql_tds::connection::tds_client::TdsClient,
    runtime: &tokio::runtime::Runtime,
    out: &mut [u8],
) -> Result<mssql_tds::connection::tds_client::PlpChunk, TdsError> {
    match client.try_read_active_plp_chunk(out)? {
        CursorPoll::Ready(chunk) => {
            #[cfg(test)]
            tests::count_plp_read(false);
            Ok(chunk)
        }
        CursorPoll::Pending => {
            #[cfg(test)]
            tests::count_plp_read(true);
            runtime.block_on(client.read_active_plp_chunk(out))
        }
    }
}

/// Consumes whatever is left of the active PLP stream and discards it.
fn drain_plp_to_end(
    client: &mut mssql_tds::connection::tds_client::TdsClient,
    runtime: &tokio::runtime::Runtime,
    scratch: &mut [u8],
) -> Result<(), TdsError> {
    loop {
        if read_plp_chunk(client, runtime, scratch)?.reached_end {
            return Ok(());
        }
    }
}

/// Writes already-encoded character data into one bound row slot.
///
/// # Safety
///
/// The binding's target and indicator pointers, after applying `bind_offset`
/// and `row_index`, must be valid for their declared slot sizes. The writable
/// target slot must not overlap `bytes`.
unsafe fn deliver_encoded_string(
    binding: &ColumnBinding,
    row_index: usize,
    bind_offset: usize,
    bytes: Cow<'_, [u8]>,
    encoding: EncodingType,
    text_output: TextOutput,
) -> RowOutcome {
    let direct_char = binding.target_type == SQL_C_CHAR
        && ((text_output.encoding.is_utf8()
            && matches!(encoding, EncodingType::Utf8)
            && std::str::from_utf8(&bytes).is_ok())
            || (text_output.encoding.is_ascii_compatible()
                && matches!(encoding, EncodingType::Utf8 | EncodingType::LcidBased(_))
                && bytes.is_ascii()));
    let direct_wchar = binding.target_type == SQL_C_WCHAR
        && matches!(encoding, EncodingType::Utf16)
        && bytes.len().is_multiple_of(2);
    let cp1252 = binding.target_type == SQL_C_WCHAR && is_cp1252(&encoding);
    let client_char = binding.target_type == SQL_C_CHAR && !text_output.encoding.is_utf8();

    if !direct_char && !direct_wchar && !cp1252 && !client_char {
        return unsafe {
            deliver_bound(
                binding,
                row_index,
                bind_offset,
                &ColumnValues::String(SqlString::new(bytes.into_owned(), encoding)),
                text_output,
            )
        };
    }

    let stride = element_stride(binding.target_type, binding.buffer_length);
    // Independent of the indicator per the ODBC "Deferred Fields" spec: see
    // `deliver_bound`'s comment on `octet_length`. This path never delivers
    // NULL (that goes through `deliver_bound` via `write_null`), so the
    // reported length always belongs on `octet_length`, not `indicator`.
    let indicator = unsafe { displaced_len_ptr(binding.strlen_or_ind_ptr, bind_offset, row_index) };
    let octet_length =
        unsafe { displaced_len_ptr(binding.octet_length_ptr, bind_offset, row_index) };
    unsafe { clear_stale_null_indicator(indicator, octet_length) };
    let slot =
        unsafe { (binding.target_value_ptr as *mut u8).add(bind_offset + row_index * stride) };

    if direct_char {
        unsafe { write_if_some(octet_length, bytes.len() as SqlLen) };
        return if unsafe { copy_with_nul(slot, stride, &bytes) } {
            RowOutcome::Info(RowIssue::StringTruncated)
        } else {
            RowOutcome::Success
        };
    }
    if client_char {
        let text = if matches!(encoding, EncodingType::Utf8) {
            String::from_utf8_lossy(&bytes)
        } else {
            let Some(encoding) = encoding.resolved_encoding() else {
                return RowOutcome::Error(RowIssue::Unsupported);
            };
            encoding.decode_without_bom_handling(&bytes).0
        };
        return unsafe { deliver_client_text(slot, octet_length, stride, &text, text_output) };
    }

    let byte_len = if cp1252 {
        bytes.len().saturating_mul(2)
    } else {
        bytes.len()
    };
    unsafe {
        write_if_some(
            octet_length,
            SqlLen::try_from(byte_len).unwrap_or(SqlLen::MAX),
        )
    };
    let buf_elements = char_buf_elements(binding.target_type, stride);
    let truncated = unsafe {
        if cp1252 {
            copy_cp1252_with_nul(slot.cast(), buf_elements, &bytes)
        } else {
            copy_bound_utf16le_with_nul(slot.cast(), buf_elements, &bytes)
        }
    };
    if truncated {
        RowOutcome::Info(RowIssue::StringTruncated)
    } else {
        RowOutcome::Success
    }
}

/// Unlike resumable SQLGetData, bound delivery discards the truncated tail.
/// Trim a split pair, but leave already-unpaired source units unchanged.
///
/// # Safety
/// Same contract as [`copy_utf16le_with_nul`].
unsafe fn copy_bound_utf16le_with_nul(
    destination: *mut SqlWChar,
    capacity: usize,
    bytes: &[u8],
) -> bool {
    let (units, _) = bytes.as_chunks::<2>();
    let copied = units.len().min(capacity.saturating_sub(1));
    let splits_pair = copied > 0
        && units.get(copied).is_some_and(|next| {
            is_surrogate_pair(
                u16::from_le_bytes(units[copied - 1]),
                u16::from_le_bytes(*next),
            )
        });
    let capacity = capacity - usize::from(splits_pair);
    // SAFETY: reducing capacity cannot extend the caller's writable range.
    unsafe { copy_utf16le_with_nul(destination, capacity, bytes) }
}

/// Delivers one value into a bound buffer outside the rowset machinery.
///
/// Used for procedure output parameters, which are the same conversion problem
/// as a fetched column but arrive on a RETURNVALUE token instead of a row.
/// Preserves the conversion's warning or error, including its SQLSTATE.
///
/// # Safety
/// `binding`'s buffers must be valid for one element.
pub(crate) unsafe fn deliver_bound_value(
    binding: &ColumnBinding,
    value: &ColumnValues,
    text_output: TextOutput,
) -> RowOutcome {
    unsafe { deliver_bound(binding, 0, 0, value, text_output) }
}

/// Writes one column value into its bound buffer slot for row `row_index`.
///
/// # Safety
/// The binding's pointers, displaced by `bind_offset`, must address at least
/// `row_index + 1` elements — the contract `SQLBindCol` places on the
/// application together with `SQL_ATTR_ROW_ARRAY_SIZE`.
unsafe fn deliver_bound(
    binding: &ColumnBinding,
    row_index: usize,
    bind_offset: usize,
    value: &ColumnValues,
    text_output: TextOutput,
) -> RowOutcome {
    // A zero stride only arises from a character or binary binding with
    // BufferLength 0, which msodbcsql treats as a length probe: the indicator
    // gets the available length and the buffer is left alone. The copy below
    // already does exactly that, so this is not rejected up front.
    let stride = element_stride(binding.target_type, binding.buffer_length);

    // SQL_ATTR_ROW_BIND_OFFSET_PTR displaces both bases by the same byte count.
    let indicator = unsafe { displaced_len_ptr(binding.strlen_or_ind_ptr, bind_offset, row_index) };
    // Independent of `indicator` per the ODBC "Deferred Fields" spec: this is
    // where the returned data's length is reported (SQL_DESC_OCTET_LENGTH_PTR),
    // while `indicator` carries only NULL status (SQL_DESC_INDICATOR_PTR).
    // `SQLBindCol` writes the same pointer to both (`ColumnBinding::write_to_record`),
    // so this is the same location as `indicator` for the common case. Every
    // delivery function in this file (`deliver_fixed_bound`,
    // `deliver_encoded_string`, `deliver_bound_plp`, `deliver_binary` and this
    // one) resolves and writes both fields the same way, so a descriptor-field
    // bind that points them at different buffers delivers to both correctly on
    // every path, never just this one.
    let octet_length =
        unsafe { displaced_len_ptr(binding.octet_length_ptr, bind_offset, row_index) };

    let is_null = matches!(value, ColumnValues::Null);
    if is_null && indicator.is_null() {
        // There is nowhere to report the NULL, and leaving the slot untouched
        // would read back as the previous row's value.
        return RowOutcome::Error(RowIssue::IndicatorRequired);
    }

    let slot = if binding.target_value_ptr.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { (binding.target_value_ptr as *mut u8).add(bind_offset + row_index * stride) }
    };

    if is_null {
        unsafe { write_if_some(indicator, SQL_NULL_DATA) };
        return RowOutcome::Success;
    }
    if let ColumnValues::Vector(value) = value {
        if !matches!(binding.target_type, SQL_C_SS_VECTOR | SQL_C_BINARY) {
            return RowOutcome::Error(RowIssue::Restricted);
        }
        // SAFETY: the displaced struct and external array belong to this bound row.
        match unsafe {
            crate::conversion::vector::write(
                value,
                binding.target_type,
                slot.cast(),
                binding.buffer_length,
                octet_length,
            )
        } {
            Ok(()) => {
                unsafe { clear_stale_null_indicator(indicator, octet_length) };
                return RowOutcome::Success;
            }
            Err(error) => return RowOutcome::Error(RowIssue::Vector(error)),
        }
    }
    if binding.target_type == SQL_C_SS_VECTOR {
        return RowOutcome::Error(RowIssue::Restricted);
    }
    if is_typed_c_target(binding.target_type) {
        let converted = unsafe {
            convert_typed_c(value, binding.target_type, slot as SqlPointer, octet_length)
        };
        if converted.is_ok() {
            unsafe { clear_stale_null_indicator(indicator, octet_length) };
        }
        return typed_conv_outcome(converted);
    }
    if binding.target_type == SQL_C_BINARY {
        let Some(bytes) = column_value_to_bytes(value) else {
            return RowOutcome::Error(RowIssue::Unsupported);
        };
        return unsafe { deliver_binary(binding, row_index, bind_offset, bytes) };
    }

    if binding.target_type != SQL_C_CHAR && binding.target_type != SQL_C_WCHAR {
        return RowOutcome::Error(RowIssue::Unsupported);
    }

    if let Some(number) = ExactNumeric::from_value(value)
        && let Some(delivered) =
            unsafe { deliver_number(binding, row_index, bind_offset, number, text_output) }
    {
        return delivered;
    }

    let cp1252 = binding.target_type == SQL_C_WCHAR
        && matches!(value, ColumnValues::String(value) if is_cp1252(value.encoding_type()));
    if binding.target_type == SQL_C_WCHAR
        && let ColumnValues::String(value) = value
        && (cp1252
            || (matches!(value.encoding_type(), EncodingType::Utf16)
                && value.bytes.len().is_multiple_of(2)))
    {
        unsafe { clear_stale_null_indicator(indicator, octet_length) };
        let byte_len = if cp1252 {
            value.bytes.len().saturating_mul(2)
        } else {
            value.bytes.len()
        };
        unsafe {
            write_if_some(
                octet_length,
                SqlLen::try_from(byte_len).unwrap_or(SqlLen::MAX),
            )
        };
        let truncated = unsafe {
            let capacity = char_buf_elements(binding.target_type, stride);
            if cp1252 {
                copy_cp1252_with_nul(slot.cast(), capacity, &value.bytes)
            } else {
                copy_bound_utf16le_with_nul(slot.cast(), capacity, &value.bytes)
            }
        };
        return if truncated || (slot.is_null() && !value.bytes.is_empty()) {
            RowOutcome::Info(RowIssue::StringTruncated)
        } else {
            RowOutcome::Success
        };
    }

    let text = match column_value_to_text(value) {
        Ok(t) => t,
        Err(TextError::Malformed) => return RowOutcome::Error(RowIssue::InvalidCharacter),
        Err(TextError::Unsupported) => return RowOutcome::Error(RowIssue::Unsupported),
    };

    unsafe { clear_stale_null_indicator(indicator, octet_length) };

    let buf_elements = char_buf_elements(binding.target_type, stride);
    let buf_elements = if matches!(value, ColumnValues::Bytes(_)) {
        if binding.target_type == SQL_C_CHAR && !text_output.encoding.is_ascii_compatible() {
            let width = match client_hex_pair_width(text_output) {
                Ok(width) => width,
                Err(diag) => return typed_conv_outcome(Err(diag)),
            };
            if buf_elements == 0 {
                0
            } else {
                whole_pair_capacity(buf_elements - 1, width) + 1
            }
        } else {
            hex_buffer_elements(buf_elements)
        }
    } else {
        buf_elements
    };
    if binding.target_type == SQL_C_WCHAR {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        unsafe { write_if_some(octet_length, (utf16.len() * 2) as SqlLen) };
        let copied = utf16.len().min(buf_elements.saturating_sub(1));
        let splits_json_pair = matches!(value, ColumnValues::Json(_))
            && copied > 0
            && utf16
                .get(copied)
                .is_some_and(|next| is_surrogate_pair(utf16[copied - 1], *next));
        let buf_elements = buf_elements - usize::from(splits_json_pair);
        let truncated = unsafe { copy_with_nul(slot as *mut SqlWChar, buf_elements, &utf16) };
        if truncated || (slot.is_null() && !utf16.is_empty()) {
            return RowOutcome::Info(RowIssue::StringTruncated);
        }
    } else {
        if !text_output.can_copy_utf8(text.as_bytes()) {
            return unsafe {
                deliver_client_text(slot, octet_length, buf_elements, &text, text_output)
            };
        }
        let bytes = text.as_bytes();
        unsafe { write_if_some(octet_length, bytes.len() as SqlLen) };
        let truncated = unsafe { copy_with_nul(slot, buf_elements, bytes) };
        if truncated || (slot.is_null() && !bytes.is_empty()) {
            return RowOutcome::Info(RowIssue::StringTruncated);
        }
    }
    RowOutcome::Success
}

/// Renders `number` on the stack and delivers it to a `SQL_C_CHAR` or
/// `SQL_C_WCHAR` binding, truncated as msodbcsql truncates it. `None` for any
/// other target, and for a narrow client whose text is not ASCII: msodbcsql has
/// no such client encoding to compare with, so the plain path keeps it.
///
/// # Safety
/// Same contract as [`deliver_bound`].
unsafe fn deliver_number(
    binding: &ColumnBinding,
    row_index: usize,
    bind_offset: usize,
    number: ExactNumeric,
    text_output: TextOutput,
) -> Option<RowOutcome> {
    let wide = match binding.target_type {
        SQL_C_WCHAR => true,
        SQL_C_CHAR => false,
        _ => return None,
    };
    let mut buf = [0_u8; DECIMAL_STR_LEN];
    let text = number.render(&mut buf);
    if !wide && !text_output.can_copy_utf8(text) {
        return None;
    }
    let stride = element_stride(binding.target_type, binding.buffer_length);
    let indicator = unsafe { displaced_len_ptr(binding.strlen_or_ind_ptr, bind_offset, row_index) };
    let octet_length =
        unsafe { displaced_len_ptr(binding.octet_length_ptr, bind_offset, row_index) };
    let slot = if binding.target_value_ptr.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { (binding.target_value_ptr as *mut u8).add(bind_offset + row_index * stride) }
    };
    let capacity = char_buf_elements(binding.target_type, stride);
    Some(unsafe {
        deliver_number_text(
            slot,
            capacity,
            wide,
            indicator,
            octet_length,
            text,
            number.is_money(),
        )
    })
}

/// Delivers a number's ASCII text, as [`ExactNumeric::render`] produces it,
/// into one `SQL_C_CHAR` or `SQL_C_WCHAR` slot of `capacity` elements, widening
/// each byte to one UTF-16 unit for the wide target and truncating as
/// [`fit_text`] describes. `SQLGetData` passes its one length pointer as both
/// `indicator` and `octet_length`, which writes the length once.
///
/// A `22003` writes nothing, as the other fetch conversions' range errors do
/// (parity deviation 58).
///
/// # Safety
/// `slot` is null or writable for `capacity` target elements; `indicator` and
/// `octet_length` follow [`clear_stale_null_indicator`]'s contract.
// Forced: with `SQLGetData` as a second caller LLVM outlined it, which cost
// bound fetch +20 instructions per row (Linux callgrind, `bound_rowset_1000`)
// and +0.5 to +2.4 % process CPU on the `fetch/rowset_*` benchmarks.
#[inline(always)]
pub(crate) unsafe fn deliver_number_text(
    slot: *mut u8,
    capacity: usize,
    wide: bool,
    indicator: *mut SqlLen,
    octet_length: *mut SqlLen,
    text: &[u8],
    money: bool,
) -> RowOutcome {
    debug_assert!(text.is_ascii());
    // With nowhere to write, every character goes undelivered.
    let (shown, length, truncated) = if slot.is_null() {
        (&text[..0], text.len(), !text.is_empty())
    } else {
        match fit_text(text, money, capacity) {
            TextFit::Fits(shown) => (shown, shown.len(), false),
            TextFit::Truncated(shown) => (shown, text.len(), true),
            TextFit::OutOfRange => return RowOutcome::Error(RowIssue::OutOfRange),
        }
    };
    unsafe { clear_stale_null_indicator(indicator, octet_length) };
    // SAFETY: `fit_text` leaves room for the terminator within `capacity`.
    unsafe { write_number_text(slot, capacity, wide, octet_length, shown, length) };
    if truncated {
        RowOutcome::Info(RowIssue::StringTruncated)
    } else {
        RowOutcome::Success
    }
}

/// Writes `shown`, which leaves room for its terminator within `capacity`
/// elements, and reports `length` characters through `octet_length`.
///
/// # Safety
/// `slot` is null or writable for `capacity` target elements, and
/// `octet_length` is null or writable for one `SqlLen`.
#[inline(always)]
pub(crate) unsafe fn write_number_text(
    slot: *mut u8,
    capacity: usize,
    wide: bool,
    octet_length: *mut SqlLen,
    shown: &[u8],
    length: usize,
) {
    let unit = if wide {
        std::mem::size_of::<SqlWChar>()
    } else {
        1
    };
    unsafe { write_if_some(octet_length, (length * unit) as SqlLen) };
    // CP1252 maps ASCII to the same code points.
    unsafe {
        if wide {
            copy_cp1252_with_nul(slot.cast(), capacity, shown);
        } else {
            copy_with_nul(slot, capacity, shown);
        }
    }
}

/// Copies binary data into one bound `SQL_C_BINARY` slot.
///
/// Binary is not a string: no terminator, and the untruncated byte count goes
/// to `octet_length` exactly as the character targets do.
///
/// # Safety
/// Same contract as [`deliver_bound`]; the target slot must not overlap `bytes`.
unsafe fn deliver_binary(
    binding: &ColumnBinding,
    row_index: usize,
    bind_offset: usize,
    bytes: &[u8],
) -> RowOutcome {
    let stride = element_stride(binding.target_type, binding.buffer_length);
    let indicator = unsafe { displaced_len_ptr(binding.strlen_or_ind_ptr, bind_offset, row_index) };
    let octet_length =
        unsafe { displaced_len_ptr(binding.octet_length_ptr, bind_offset, row_index) };
    unsafe { clear_stale_null_indicator(indicator, octet_length) };
    unsafe { write_if_some(octet_length, bytes.len() as SqlLen) };
    let take = bytes.len().min(stride);
    if take > 0 {
        let slot =
            unsafe { (binding.target_value_ptr as *mut u8).add(bind_offset + row_index * stride) };
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), slot, take) };
    }
    if take < bytes.len() {
        RowOutcome::Info(RowIssue::StringTruncated)
    } else {
        RowOutcome::Success
    }
}

fn typed_conv_outcome(converted: Result<ConvOk, ConvError>) -> RowOutcome {
    match converted {
        Ok(ConvOk::Exact) => RowOutcome::Success,
        Ok(ConvOk::Truncated) => RowOutcome::Info(RowIssue::FractionalTruncated),
        Err(ConvError::OutOfRange) => RowOutcome::Error(RowIssue::OutOfRange),
        Err(ConvError::InvalidDatetimeFormat) => RowOutcome::Error(RowIssue::InvalidDatetimeFormat),
        Err(ConvError::DatetimeFieldOverflow) => RowOutcome::Error(RowIssue::DatetimeFieldOverflow),
        Err(ConvError::Restricted) => RowOutcome::Error(RowIssue::Restricted),
        Err(ConvError::InvalidCharacterValue) => RowOutcome::Error(RowIssue::InvalidCharacter),
        Err(ConvError::Internal) => RowOutcome::Error(RowIssue::Internal),
        Err(ConvError::NotHandledHere) => RowOutcome::Error(RowIssue::Unsupported),
    }
}

/// Writes one exact fixed-width value and its byte-count indicator.
///
/// # Safety
///
/// The binding's target pointer, after applying `bind_offset` and `row_index`,
/// must be null or writable for `T`; its displaced indicator and octet-length
/// pointers must each be null or writable for one `SqlLen`.
/// `T` must be the exact fixed-width C type selected by the binding.
unsafe fn deliver_fixed_bound<T: Copy>(
    binding: &ColumnBinding,
    row_index: usize,
    bind_offset: usize,
    value: T,
) -> RowOutcome {
    let stride = std::mem::size_of::<T>();
    debug_assert_eq!(
        stride,
        element_stride(binding.target_type, binding.buffer_length)
    );
    // Independent of the indicator per the ODBC "Deferred Fields" spec: see
    // `deliver_bound`'s comment on `octet_length`. This path never delivers
    // NULL (that goes through `deliver_bound` via `write_null`), so the
    // reported size always belongs on `octet_length`, not `indicator`.
    let indicator = unsafe { displaced_len_ptr(binding.strlen_or_ind_ptr, bind_offset, row_index) };
    let octet_length =
        unsafe { displaced_len_ptr(binding.octet_length_ptr, bind_offset, row_index) };
    unsafe { clear_stale_null_indicator(indicator, octet_length) };
    if !binding.target_value_ptr.is_null() {
        let slot =
            unsafe { (binding.target_value_ptr as *mut u8).add(bind_offset + row_index * stride) };
        unsafe { slot.cast::<T>().write_unaligned(value) };
    }
    let size = SqlLen::try_from(std::mem::size_of::<T>()).unwrap_or(SqlLen::MAX);
    unsafe { write_if_some(octet_length, size) };
    RowOutcome::Success
}

/// Capacity of one bound slot in target elements, so a `SQL_C_WCHAR` buffer is
/// measured in UTF-16 code units rather than bytes.
fn char_buf_elements(target_type: SqlSmallInt, stride: usize) -> usize {
    if target_type == SQL_C_WCHAR {
        stride / std::mem::size_of::<SqlWChar>()
    } else {
        stride
    }
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;
    use crate::api::bind_col::sql_bind_col;
    use crate::api::odbc_types::{
        SQL_ATTR_ROW_ARRAY_SIZE, SQL_ATTR_ROW_BIND_TYPE, SQL_C_BINARY, SQL_C_SLONG,
        SQL_DESC_ARRAY_SIZE, SQL_DESC_ARRAY_STATUS_PTR, SQL_DESC_BIND_OFFSET_PTR,
        SQL_DESC_BIND_TYPE, SQL_DESC_CONCISE_TYPE, SQL_DESC_DATA_PTR, SQL_DESC_INDICATOR_PTR,
        SQL_DESC_OCTET_LENGTH_PTR, SQL_DESC_ROWS_PROCESSED_PTR, SQL_FETCH_ABSOLUTE,
        SQL_FETCH_FIRST, SQL_FETCH_LAST, SQL_FETCH_PRIOR, SQL_FETCH_RELATIVE, SQL_GUID,
        SQL_INTEGER, SQL_WVARCHAR,
    };
    use crate::api::sqlstate::SQLSTATE_HY106;
    use crate::api::sqlstate::{
        ERR_CONNECTION_BUSY, SQLSTATE_08S01, SQLSTATE_24000, SQLSTATE_HY000,
    };
    use crate::conversion::numeric_text::reference_text;
    use crate::handles::dbc::DbcHandle;
    use crate::handles::stmt::STMT_STATE_CURSOR_OPEN;
    use crate::test_support::TestHandles;
    use crate::test_support::allocations_during;
    use crate::test_support::assert_last_diag;
    use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};
    use mssql_tds::test_client_support::{
        col_metadata_empty, done_no_more, done_select_no_more, int_columns, mixed_lob_columns,
        tds_client_from_int_rows, tds_client_from_int_rows_with_trailing_tokens,
        tds_client_from_mixed_lob_prefix_rows, tds_client_from_partial_int_rows,
        tds_client_from_tokens,
    };

    #[test]
    fn row_outcomes_fit_in_two_bytes() {
        assert!(size_of::<RowIssue>() <= 1);
        assert!(size_of::<RowOutcome>() <= 2);
    }

    #[test]
    fn client_conversion_errors_preserve_state_and_message() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        for (error, expected) in [
            (ConvError::Internal, ERR_INTERNAL_CONVERSION),
            (
                ConvError::InvalidCharacterValue,
                ERR_INVALID_CHARACTER_VALUE,
            ),
        ] {
            let outcome = typed_conv_outcome(Err(error));
            assert_eq!(outcome.status(), SQL_ROW_ERROR);
            assert_eq!(
                RowOutcome::Info(RowIssue::StringTruncated).merge(outcome),
                outcome
            );
            outcome.issue().unwrap().post(&mut state);
            let diagnostic = state.diag_records.last().unwrap();
            assert_eq!(diagnostic.sql_state, expected.state);
            assert!(diagnostic.message.ends_with(expected.text));
        }
    }

    fn set_row_array_size(h: &TestHandles, value: SqlULen) {
        let ard = unsafe { handle_from_raw::<DescHandle>(h.ard()) };
        ard.inner.lock().unwrap().header.array_size = value;
    }

    /// Writes the IRD header directly, bypassing the attribute's state gates.
    fn set_rows_fetched_ptr(h: &TestHandles, ptr: *mut SqlULen) {
        let ird = unsafe { handle_from_raw::<DescHandle>(h.ird()) };
        ird.inner.lock().unwrap().header.rows_processed_ptr = ptr.cast();
    }

    fn set_row_status_ptr(h: &TestHandles, ptr: *mut SqlUSmallInt) {
        let ird = unsafe { handle_from_raw::<DescHandle>(h.ird()) };
        ird.inner.lock().unwrap().header.array_status_ptr = ptr.cast();
    }

    fn binding(
        column_number: SqlUSmallInt,
        target_type: SqlSmallInt,
        target_value_ptr: SqlPointer,
        buffer_length: SqlLen,
        strlen_or_ind_ptr: *mut SqlLen,
    ) -> ColumnBinding {
        ColumnBinding {
            column_number,
            target_type,
            target_value_ptr,
            buffer_length,
            strlen_or_ind_ptr,
            octet_length_ptr: strlen_or_ind_ptr,
        }
    }

    fn open_cursor(h: &TestHandles) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut s = stmt.inner.lock().unwrap();
        s.set_state(STMT_STATE_CURSOR_OPEN);
    }

    fn last_state(h: &TestHandles) -> [u8; 5] {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        s.diag_records.last().unwrap().sql_state
    }

    fn client_output(code_page: u32, warn_on_loss: bool) -> TextOutput {
        TextOutput {
            encoding: crate::conversion::client_encoding::ClientEncoding::for_code_page(code_page)
                .unwrap(),
            warn_on_loss,
        }
    }

    fn cp1252_loss_bytes(text: &str) -> Vec<u8> {
        // Win32/glibc and musl have different native substitution characters.
        let encoded = client_output(1252, true).encoding.encode(text).unwrap();
        encoded.bytes.into_owned()
    }

    #[test]
    fn bound_vector_rows_use_struct_stride_and_preserve_null_slots() {
        use crate::api::odbc_types::SqlSsVectorLayout;
        use mssql_tds::datatypes::sql_vector::SqlVector;
        for subtype in [0, 1] {
            let value = if subtype == 0 {
                SqlVector::try_from_f32(vec![1.0, -2.0]).unwrap()
            } else {
                SqlVector::try_from_f16(vec![1.0, -2.0]).unwrap()
            };
            let mut elements = [[99.0f32; 2]; 3];
            let mut headers = elements.each_mut().map(|data| SqlSsVectorLayout {
                dimensions: -1,
                base_type: -1,
                data: data.as_mut_ptr(),
            });
            let mut lengths = [-99; 3];
            let binding = binding(
                1,
                SQL_C_SS_VECTOR,
                headers.as_mut_ptr().cast(),
                crate::conversion::vector::buffer_size(2) as SqlLen,
                lengths.as_mut_ptr(),
            );
            for row in 0..3 {
                assert_eq!(headers[row].data, elements[row].as_mut_ptr());
                let column = if row == 1 {
                    ColumnValues::Null
                } else {
                    ColumnValues::Vector(value.clone())
                };
                assert_eq!(
                    unsafe { deliver_bound(&binding, row, 0, &column, client_output(1252, false)) },
                    RowOutcome::Success
                );
            }
            assert_eq!(elements, [[1.0, -2.0], [99.0, 99.0], [1.0, -2.0]]);
            assert_eq!(
                lengths,
                [binding.buffer_length, SQL_NULL_DATA, binding.buffer_length]
            );
            assert_eq!(headers[1].dimensions, -1);
            assert_eq!(headers[0].base_type, subtype);
            assert_eq!(headers[2].dimensions, 2);
        }
    }

    /// FLOAT16 is 2 bytes per element on the wire but a 4-byte float in the
    /// client buffer. The pre-row check uses the wire size, as msodbcsql's
    /// `VerifyUserVectorBufferSize` does (`sqlcfunc.cpp:4005-4012`), so a buffer
    /// between the two passes it and delivery reports 22027 without writing.
    #[test]
    fn bound_float16_buffer_between_wire_and_client_size_fails_in_delivery() {
        use crate::api::odbc_types::SqlSsVectorLayout;
        use crate::conversion::vector::{VectorError, buffer_size, vector_column};
        use mssql_tds::datatypes::sql_vector::SqlVector;
        use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
        let wire_sized = (size_of::<SqlSsVectorLayout>() + 3 * 2) as SqlLen;
        assert!(wire_sized < buffer_size(3) as SqlLen);
        let mut elements = [99.0f32; 3];
        let mut header = SqlSsVectorLayout {
            dimensions: -1,
            base_type: -1,
            data: elements.as_mut_ptr(),
        };
        let mut length: SqlLen = -99;
        let binding = binding(
            1,
            SQL_C_SS_VECTOR,
            (&raw mut header).cast(),
            wire_sized,
            &raw mut length,
        );
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.begin_result_set(vec![vector_column(3, VectorBaseType::Float16)]);
            assert_eq!(
                check_restricted_bindings(&state, std::slice::from_ref(&binding), &[], true),
                Ok(None)
            );
        }
        let value = ColumnValues::Vector(SqlVector::try_from_f16(vec![1.0, -2.0, 3.5]).unwrap());
        assert_eq!(
            unsafe { deliver_bound(&binding, 0, 0, &value, client_output(1252, false)) },
            RowOutcome::Error(RowIssue::Vector(VectorError::BufferSize))
        );
        assert_eq!((header.dimensions, length, elements), (-1, -99, [99.0; 3]));
    }

    #[test]
    fn bound_binary_vector_supports_offset_and_output_parameter_delivery() {
        let value = ColumnValues::Vector(
            mssql_tds::datatypes::sql_vector::SqlVector::try_from_f16(vec![1.0, -2.0]).unwrap(),
        );
        let size = crate::conversion::vector::buffer_size(2);
        let mut bytes = vec![0xccu8; size * 3 + 1];
        let mut length_bytes = [0u8; size_of::<SqlLen>() * 3 + 1];
        let binding = binding(
            1,
            SQL_C_BINARY,
            bytes.as_mut_ptr().cast(),
            size as SqlLen,
            length_bytes.as_mut_ptr().cast(),
        );
        assert_eq!(
            unsafe { deliver_bound(&binding, 1, 1, &value, client_output(1252, false)) },
            RowOutcome::Success
        );
        let ptr = unsafe { bytes.as_mut_ptr().add(1 + size).cast() };
        let result = unsafe { crate::conversion::vector::read(ptr, size as SqlLen) }.unwrap();
        assert_eq!(result.as_f32(), Some(&[1.0, -2.0][..]));
        assert!(bytes[..1 + size].iter().all(|byte| *byte == 0xcc));
        assert_eq!(
            unsafe {
                length_bytes
                    .as_ptr()
                    .add(1 + size_of::<SqlLen>())
                    .cast::<SqlLen>()
                    .read_unaligned()
            },
            size as SqlLen
        );
        assert_eq!(
            unsafe { deliver_bound_value(&binding, &value, client_output(1252, false)) },
            RowOutcome::Success
        );
        let result =
            unsafe { crate::conversion::vector::read(binding.target_value_ptr, size as SqlLen) }
                .unwrap();
        assert_eq!(
            result.base_type,
            mssql_tds::datatypes::sqldatatypes::VectorBaseType::Float16
        );
    }

    #[test]
    fn bound_client_text_uses_target_bytes_and_whole_characters() {
        for (code_page, text, expected) in [
            (1252, "é€", &b"\xe9\x80"[..]),
            (932, "あい", &b"\x82\xa0\x82\xa2"[..]),
        ] {
            let text_output = client_output(code_page, true);
            for source_encoding in [EncodingType::Utf8, EncodingType::Utf16] {
                let source = if matches!(source_encoding, EncodingType::Utf16) {
                    text.encode_utf16()
                        .flat_map(u16::to_le_bytes)
                        .collect::<Vec<_>>()
                } else {
                    text.as_bytes().to_vec()
                };
                for capacity in 0..=expected.len() + 1 {
                    let mut output = [0xcc_u8; 16];
                    let mut length = -99;
                    let binding = binding(
                        1,
                        SQL_C_CHAR,
                        unsafe { output.as_mut_ptr().add(1).cast() },
                        capacity as SqlLen,
                        &mut length,
                    );
                    let outcome = unsafe {
                        deliver_encoded_string(
                            &binding,
                            0,
                            0,
                            Cow::Borrowed(&source),
                            source_encoding,
                            text_output,
                        )
                    };
                    let unit = if code_page == 932 { 2 } else { 1 };
                    let take = (capacity.saturating_sub(1) / unit * unit).min(expected.len());
                    assert_eq!(outcome, client_text_outcome(take < expected.len(), false));
                    assert_eq!(length, expected.len() as SqlLen);
                    assert_eq!(&output[1..1 + take], &expected[..take]);
                    if capacity > 0 {
                        assert_eq!(output[1 + take], 0);
                    }
                    assert_eq!(output[0], 0xcc);
                    assert!(output[1 + capacity..].iter().all(|byte| *byte == 0xcc));
                }
            }
        }
    }

    #[test]
    fn bound_client_text_replaces_invalid_utf8() {
        let expected = cp1252_loss_bytes("A\u{FFFD}B");
        let mut output = [0xcc_u8; 8];
        let mut length = -99;
        let binding = binding(1, SQL_C_CHAR, output.as_mut_ptr().cast(), 8, &mut length);
        let outcome = unsafe {
            deliver_encoded_string(
                &binding,
                0,
                0,
                Cow::Borrowed(&[0x41, 0xFF, 0x42]),
                EncodingType::Utf8,
                client_output(1252, false),
            )
        };
        assert_eq!(outcome, client_text_outcome(false, false));
        assert_eq!(length, expected.len() as SqlLen);
        assert_eq!(&output[..expected.len()], expected.as_slice());
        assert_eq!(output[expected.len()], 0);
    }

    #[test]
    fn bound_client_text_reports_only_delivered_loss_and_keeps_both_warnings() {
        let expected = cp1252_loss_bytes("AあZ");
        let had_loss = client_output(1252, true)
            .encoding
            .encode("AあZ")
            .unwrap()
            .had_loss;
        for warn_on_loss in [false, true] {
            for capacity in [2, 3, 4] {
                let mut output = [0xcc_u8; 8];
                let mut length = -99;
                let value = ColumnValues::String(SqlString::from_utf8_string("AあZ".into()));
                let binding = binding(
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    capacity,
                    &mut length,
                );
                let outcome = unsafe {
                    deliver_bound_value(&binding, &value, client_output(1252, warn_on_loss))
                };
                let take = capacity as usize - 1;
                assert_eq!(&output[..take], &expected[..take]);
                assert_eq!(output[take], 0);
                assert_eq!(length, 3);
                assert_eq!(
                    outcome,
                    client_text_outcome(capacity < 4, warn_on_loss && had_loss && take >= 2)
                );
            }
        }
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        RowIssue::StringTruncatedWithCodePageLoss.post(&mut state);
        assert_eq!(state.diag_records.len(), 2);
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_01004);
        assert_eq!(state.diag_records[1].sql_state, SQLSTATE_01000);
        assert_eq!(
            RowOutcome::Info(RowIssue::CodePageLoss)
                .merge(RowOutcome::Info(RowIssue::StringTruncated)),
            RowOutcome::Info(RowIssue::StringTruncatedWithCodePageLoss)
        );
        let diagnostic = ERR_INTERNAL_CONVERSION;
        typed_conv_outcome(Err(ConvError::Internal))
            .issue()
            .unwrap()
            .post(&mut state);
        assert_eq!(
            state.diag_records.last().unwrap().sql_state,
            diagnostic.state
        );
    }

    #[test]
    fn bound_client_text_decodes_collations_and_variant_writer_uses_snapshot() {
        use mssql_tds::token::tokens::SqlCollation;

        let substituted = cp1252_loss_bytes("あ");
        for (lcid, source, code_page, expected, loss) in [
            (0x0409, &b"\xe9\x80"[..], 1252, &b"\xe9\x80"[..], false),
            (0x0411, &b"\x82\xa0"[..], 932, &b"\x82\xa0"[..], false),
            (0x0411, &b"\x82\xa0"[..], 1252, substituted.as_slice(), true),
        ] {
            let source_encoding = EncodingType::LcidBased(SqlCollation {
                info: lcid,
                lcid_language_id: lcid as i32,
                col_flags: 0,
                sort_id: 0,
            });
            let mut output = [[0xcc_u8; 8]; 2];
            let mut lengths = [-99; 2];
            let bindings = [binding(
                1,
                SQL_C_CHAR,
                output.as_mut_ptr().cast(),
                8,
                lengths.as_mut_ptr(),
            )];
            let mut writer = BoundRowWriter::new(&bindings, 1, 0, client_output(code_page, true));
            writer.write_variant_base_type(0, TdsDataType::BigVarChar);
            writer.write_string(0, Cow::Borrowed(source), source_encoding);
            assert_eq!(writer.outcome, client_text_outcome(false, loss));
            assert_eq!(output[0], [0xcc; 8]);
            assert_eq!(&output[1][..expected.len()], expected);
            assert_eq!(output[1][expected.len()], 0);
            assert_eq!(lengths, [-99, expected.len() as SqlLen]);
        }
    }

    #[test]
    fn bound_hex_capacity_keeps_whole_encoded_pairs() {
        for width in [2, 4, 8] {
            for capacity in 0..=24 {
                let take = whole_pair_capacity(capacity, width);
                assert!(take <= capacity);
                assert_eq!(take % width, 0);
                assert!(capacity - take < width);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn bound_non_ascii_compatible_client_keeps_hex_pairs_and_lengths() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let text_output = client_output(12000, false);
        let expected: Vec<u8> = "ABCD"
            .chars()
            .flat_map(|ch| u32::from(ch).to_le_bytes())
            .collect();
        let value = ColumnValues::Bytes(vec![0xab, 0xcd]);
        let response = QueryResponse::new(
            vec![
                ColumnDefinition::new("", SqlDataType::NVarCharMax),
                ColumnDefinition::new("", SqlDataType::Int),
            ],
            vec![Row::new(vec![
                ColumnValue::NVarCharMax(vec![vec![0xcdab]]),
                ColumnValue::Int(42),
            ])],
        );
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = crate::test_support::connect_mock_server(dbc, "SELECT native_hex", response);
        let mut state = dbc.inner.lock().unwrap();
        let client = state.wire.client_mut_for_test().unwrap();
        for capacity in 0..=expected.len() + 1 {
            let take = whole_pair_capacity(capacity.saturating_sub(1), 8);
            for plp in [false, true] {
                let mut output = [0xcc_u8; 24];
                let mut length = -99;
                let binding = binding(
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    capacity as SqlLen,
                    &mut length,
                );
                let outcome = if plp {
                    dbc.runtime
                        .block_on(client.execute("SELECT native_hex".into(), ()))
                        .unwrap();
                    assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
                    assert!(matches!(
                        dbc.runtime.block_on(client.read_row_column(0)).unwrap(),
                        CursorColumn::PlpStreaming { .. }
                    ));
                    let mut scratch = [0; 1];
                    let outcome = unsafe {
                        deliver_bound_plp(
                            client,
                            &dbc.runtime,
                            &binding,
                            0,
                            0,
                            Some(PlpColumnInfo {
                                wire_encoding: PlpEncoding::Binary,
                                text_encoding: None,
                            }),
                            &mut scratch,
                            text_output,
                        )
                    }
                    .unwrap();
                    assert!(matches!(
                        dbc.runtime.block_on(client.read_row_column(1)).unwrap(),
                        CursorColumn::Value {
                            value: ColumnValues::Int(42),
                            ..
                        }
                    ));
                    assert!(!dbc.runtime.block_on(client.next_row_cursor()).unwrap());
                    outcome
                } else {
                    unsafe { deliver_bound_value(&binding, &value, text_output) }
                };
                assert_eq!(outcome, client_text_outcome(take < expected.len(), false));
                assert_eq!(length, 16);
                assert_eq!(&output[..take], &expected[..take]);
                if capacity > 0 {
                    assert_eq!(output[take], 0);
                }
                assert!(output[capacity..].iter().all(|byte| *byte == 0xcc));
            }
        }
        let mut output = [0xcc_u8; 16];
        let mut length = -99;
        let binding = binding(1, SQL_C_CHAR, output.as_mut_ptr().cast(), 16, &mut length);
        assert_eq!(
            unsafe {
                deliver_encoded_string(
                    &binding,
                    0,
                    0,
                    Cow::Borrowed(b"AB"),
                    EncodingType::Utf8,
                    text_output,
                )
            },
            RowOutcome::Success
        );
        assert_eq!(length, 8);
        assert_eq!(&output[..9], b"A\0\0\0B\0\0\0\0");
    }

    #[test]
    fn bound_client_encoding_preserves_wide_and_binary_outputs() {
        let value = ColumnValues::String(SqlString::from_utf8_string("éあ😀".into()));
        for target in [SQL_C_WCHAR, SQL_C_BINARY] {
            for capacity in [0, 3, 7, 16] {
                let mut baseline = [0xcc_u8; 16];
                let mut expected_length = -99;
                let baseline_binding = binding(
                    1,
                    target,
                    baseline.as_mut_ptr().cast(),
                    capacity,
                    &mut expected_length,
                );
                let expected =
                    unsafe { deliver_bound_value(&baseline_binding, &value, TextOutput::UTF8) };
                for code_page in [1252, 932] {
                    let mut output = [0xcc_u8; 16];
                    let mut length = -99;
                    let binding =
                        binding(1, target, output.as_mut_ptr().cast(), capacity, &mut length);
                    assert_eq!(
                        unsafe {
                            deliver_bound_value(&binding, &value, client_output(code_page, true))
                        },
                        expected
                    );
                    assert_eq!(output, baseline);
                    assert_eq!(length, expected_length);
                }
            }
        }
    }

    #[test]
    fn bound_client_plp_carries_source_and_target_characters_and_drains() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        use mssql_tds::token::tokens::SqlCollation;

        let cp932 = EncodingType::LcidBased(SqlCollation {
            info: 0x0411,
            lcid_language_id: 0x0411,
            col_flags: 0,
            sort_id: 0,
        });
        let cp1252 = EncodingType::LcidBased(SqlCollation {
            info: 0x0409,
            lcid_language_id: 0x0409,
            col_flags: 0,
            sort_id: 0,
        });
        let supplementary_loss = cp1252_loss_bytes("A😀Z");
        let dbcs_loss = cp1252_loss_bytes("あい");
        // The system GB18030 converter can transliterate this character
        // differently across platforms; this test covers PLP delivery.
        #[cfg(unix)]
        let gb18030_output = client_output(54936, false).encoding.encode("𠀀").unwrap();
        let cases = [
            (
                EncodingType::Utf16,
                PlpEncoding::Utf16Text,
                vec![0x41, 0x00, 0x3d, 0xd8, 0x00, 0xde, 0x5a, 0x00],
                1252,
                supplementary_loss.as_slice(),
                client_output(1252, true)
                    .encoding
                    .encode("A😀Z")
                    .unwrap()
                    .had_loss,
            ),
            #[cfg(unix)]
            (
                EncodingType::Utf16,
                PlpEncoding::Utf16Text,
                vec![0x40, 0xd8, 0x00, 0xdc],
                54936,
                gb18030_output.bytes.as_ref(),
                gb18030_output.had_loss,
            ),
            (
                EncodingType::Utf16,
                PlpEncoding::Utf16Text,
                vec![0x42, 0x30, 0x44, 0x30],
                932,
                &b"\x82\xa0\x82\xa2"[..],
                false,
            ),
            (
                cp932,
                PlpEncoding::SingleByteText,
                vec![0x82, 0xa0, 0x82, 0xa2],
                932,
                &b"\x82\xa0\x82\xa2"[..],
                false,
            ),
            (
                cp932,
                PlpEncoding::SingleByteText,
                vec![0x82, 0xa0, 0x82, 0xa2],
                1252,
                dbcs_loss.as_slice(),
                client_output(1252, true)
                    .encoding
                    .encode("あい")
                    .unwrap()
                    .had_loss,
            ),
            (
                cp1252,
                PlpEncoding::SingleByteText,
                vec![0xe9, 0x80],
                1252,
                &b"\xe9\x80"[..],
                false,
            ),
            (
                EncodingType::Utf8,
                PlpEncoding::Utf8Text,
                "あZ".as_bytes().to_vec(),
                932,
                &b"\x82\xa0Z"[..],
                false,
            ),
        ];
        for (source_encoding, wire_encoding, source, code_page, expected, had_loss) in cases {
            // The raw UTF-16 carrier provides arbitrary even-sized payloads.
            // One-byte scratch reads independently force every source split.
            let chunks = source
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| vec![u16::from_le_bytes(*pair)])
                .collect();
            let response = QueryResponse::new(
                vec![
                    ColumnDefinition::new("", SqlDataType::NVarCharMax),
                    ColumnDefinition::new("", SqlDataType::Int),
                ],
                vec![Row::new(vec![
                    ColumnValue::NVarCharMax(chunks),
                    ColumnValue::Int(42),
                ])],
            );
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let _server =
                crate::test_support::connect_mock_server(dbc, "SELECT client_plp", response);
            let mut state = dbc.inner.lock().unwrap();
            let client = state.wire.client_mut_for_test().unwrap();
            for warn_on_loss in [false, true] {
                for capacity in 0..=expected.len() + 1 {
                    dbc.runtime
                        .block_on(client.execute("SELECT client_plp".into(), ()))
                        .unwrap();
                    assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
                    assert!(matches!(
                        dbc.runtime.block_on(client.read_row_column(0)).unwrap(),
                        CursorColumn::PlpStreaming { .. }
                    ));
                    let mut output = [0xcc_u8; 16];
                    let mut length = -99;
                    let binding = binding(
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        capacity as SqlLen,
                        &mut length,
                    );
                    let text_output = client_output(code_page, warn_on_loss);
                    let take = text_output
                        .encoding
                        .prefix_len(expected, capacity.saturating_sub(1))
                        .unwrap();
                    let mut scratch = [0; 1];
                    let outcome = unsafe {
                        deliver_bound_plp(
                            client,
                            &dbc.runtime,
                            &binding,
                            0,
                            0,
                            Some(PlpColumnInfo {
                                wire_encoding,
                                text_encoding: Some(source_encoding),
                            }),
                            &mut scratch,
                            text_output,
                        )
                    }
                    .unwrap();
                    let loss_offset = usize::from(expected.first() == Some(&b'A'));
                    let loss_in_prefix = had_loss && take > loss_offset;
                    assert_eq!(
                        outcome,
                        client_text_outcome(take < expected.len(), warn_on_loss && loss_in_prefix)
                    );
                    assert_eq!(
                        length,
                        if take < expected.len() && wire_encoding == PlpEncoding::Utf16Text {
                            SQL_NO_TOTAL
                        } else if take == 0
                            && source.len() > expected.len()
                            && wire_encoding == PlpEncoding::SingleByteText
                        {
                            // One two-byte source character was converted to
                            // one substitute; the unread pair is still wire bytes.
                            (source.len() - 1) as SqlLen
                        } else {
                            expected.len() as SqlLen
                        }
                    );
                    assert_eq!(&output[..take], &expected[..take]);
                    if capacity > 0 {
                        assert_eq!(output[take], 0);
                    }
                    assert!(output[capacity..].iter().all(|byte| *byte == 0xcc));
                    assert!(matches!(
                        dbc.runtime.block_on(client.read_row_column(1)).unwrap(),
                        CursorColumn::Value {
                            value: ColumnValues::Int(42),
                            ..
                        }
                    ));
                    assert!(!dbc.runtime.block_on(client.next_row_cursor()).unwrap());
                }
            }
        }
    }

    #[test]
    fn fetch_preserves_allocated_encoding_and_statement_warning_setting() {
        let encoding = client_output(932, false).encoding;
        let h = TestHandles::with_env_dbc_stmt_encoding(encoding);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(stmt.inner.lock().unwrap().text_output.encoding, encoding);
        for warn_on_loss in [true, false] {
            // Model a setter's fan-out occurring after an older DBC snapshot.
            dbc.inner.lock().unwrap().warn_on_cp_error = !warn_on_loss;
            stmt.inner.lock().unwrap().text_output.warn_on_loss = warn_on_loss;
            assert_eq!(
                unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
                SQL_ERROR
            );
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.text_output.encoding, encoding);
            assert_eq!(state.text_output.warn_on_loss, warn_on_loss);
            assert_eq!(
                state.diag_records[0].sql_state,
                ERR_INVALID_CURSOR_STATE.state
            );
        }
    }

    #[test]
    fn fetch_uses_allocated_client_encoding_for_bound_row_arrays() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let substituted = cp1252_loss_bytes("あ");
        for plp in [false, true] {
            for (code_page, text, expected, warn_on_loss) in [
                (1252, "é€", &b"\xe9\x80"[..], true),
                (932, "あい", &b"\x82\xa0\x82\xa2"[..], true),
                (1252, "あ", substituted.as_slice(), true),
                (1252, "あ", substituted.as_slice(), false),
            ] {
                let rows = (0..2)
                    .map(|_| {
                        Row::new(vec![if plp {
                            ColumnValue::NVarCharMax(vec![text.encode_utf16().collect()])
                        } else {
                            ColumnValue::NVarChar(text.into())
                        }])
                    })
                    .collect();
                let response = QueryResponse::new(
                    vec![ColumnDefinition::new(
                        "",
                        if plp {
                            SqlDataType::NVarCharMax
                        } else {
                            SqlDataType::NVarChar
                        },
                    )],
                    rows,
                );
                let text_output = client_output(code_page, warn_on_loss);
                let h = TestHandles::with_env_dbc_stmt_encoding(text_output.encoding);
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                let _server =
                    crate::test_support::connect_mock_server(dbc, "SELECT client_rows", response);
                let mut output = [[0xcc_u8; 8]; 2];
                let mut lengths = [-99; 2];
                let mut statuses = [SQL_ROW_NOROW; 2];
                let mut fetched = 0;
                assert_eq!(
                    unsafe {
                        crate::api::set_connect_attr::sql_set_connect_attr_w(
                            h.dbc,
                            crate::api::odbc_types::SQL_COPT_SS_WARN_ON_CP_ERROR,
                            usize::from(warn_on_loss) as SqlPointer,
                            0,
                        )
                    },
                    SQL_SUCCESS
                );
                let sql: Vec<u16> = "SELECT client_rows\0".encode_utf16().collect();
                assert_eq!(
                    unsafe {
                        crate::api::exec_direct::sql_exec_direct_w(
                            h.stmt,
                            sql.as_ptr(),
                            crate::api::odbc_types::SQL_NTS as _,
                        )
                    },
                    SQL_SUCCESS
                );
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                set_row_array_size(&h, 2);
                set_rows_fetched_ptr(&h, &mut fetched);
                set_row_status_ptr(&h, statuses.as_mut_ptr());
                assert_eq!(
                    unsafe {
                        sql_bind_col(
                            h.stmt,
                            1,
                            SQL_C_CHAR,
                            output.as_mut_ptr().cast(),
                            8,
                            lengths.as_mut_ptr(),
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(
                    unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
                    SQL_SUCCESS
                );
                assert_eq!(fetched, 2);
                for row in 0..2 {
                    assert_eq!(&output[row][..expected.len()], expected);
                    assert_eq!(output[row][expected.len()], 0);
                    assert_eq!(lengths[row], expected.len() as SqlLen);
                    assert_eq!(statuses[row], SQL_ROW_SUCCESS);
                }
                assert_eq!(
                    stmt.inner.lock().unwrap().text_output.encoding,
                    text_output.encoding
                );
                assert_eq!(
                    stmt.inner.lock().unwrap().text_output.warn_on_loss,
                    warn_on_loss
                );
                assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
            }
        }
    }

    #[test]
    fn client_codec_fetch_failures_preserve_diagnostics_and_following_columns() {
        use crate::conversion::client_encoding::test_support::{Call, with_failure};
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let cases = [
            (932, Call::Encode, 0, 8, false),
            (932, Call::Prefix, 0, 8, false),
            #[cfg(windows)]
            (1252, Call::Encode, 1, 2, false),
            #[cfg(unix)]
            (12000, Call::Encode, 0, 8, true),
        ];
        for plp in [false, true] {
            for (code_page, call, after, capacity, binary) in cases {
                if binary && !plp {
                    continue;
                }
                let text = "\u{3042}\u{3044}";
                let encoding = client_output(code_page, true).encoding;
                let h = TestHandles::with_env_dbc_stmt_encoding(encoding);
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                stmt.inner.lock().unwrap().text_output.warn_on_loss = true;
                let response = QueryResponse::new(
                    vec![
                        ColumnDefinition::new(
                            "value",
                            if binary {
                                SqlDataType::VarBinaryMax
                            } else if plp {
                                SqlDataType::NVarCharMax
                            } else {
                                SqlDataType::NVarChar
                            },
                        ),
                        ColumnDefinition::new("following", SqlDataType::Int),
                    ],
                    vec![Row::new(vec![
                        if binary {
                            ColumnValue::VarBinaryMax(vec![vec![0xab]])
                        } else if plp {
                            ColumnValue::NVarCharMax(vec![text.encode_utf16().collect()])
                        } else {
                            ColumnValue::NVarChar(text.into())
                        },
                        ColumnValue::Int(42),
                    ])],
                );
                let _server =
                    crate::test_support::connect_mock_server(dbc, "SELECT codec_failure", response);
                let sql: Vec<u16> = "SELECT codec_failure".encode_utf16().collect();
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLExecDirectW(
                            h.stmt,
                            sql.as_ptr(),
                            sql.len().try_into().unwrap(),
                        )
                    },
                    SQL_SUCCESS
                );
                let mut output = [0xcc; 8];
                let mut length = -99;
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLBindCol(
                            h.stmt,
                            1,
                            SQL_C_CHAR,
                            output.as_mut_ptr().cast(),
                            capacity,
                            &mut length,
                        )
                    },
                    SQL_SUCCESS
                );
                let rc = with_failure(call, after, || unsafe {
                    crate::api::exports::SQLFetch(h.stmt)
                });
                assert_eq!(rc, SQL_ERROR);
                {
                    let state = stmt.inner.lock().unwrap();
                    let diagnostic = state.diag_records.last().unwrap();
                    assert_eq!(diagnostic.sql_state, ERR_INTERNAL_CONVERSION.state);
                    assert!(diagnostic.message.ends_with(ERR_INTERNAL_CONVERSION.text));
                }
                let mut following = 0_i32;
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            h.stmt,
                            2,
                            SQL_C_SLONG,
                            (&raw mut following).cast(),
                            4,
                            &mut length,
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(following, 42);
                assert_eq!(length, 4);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn client_codec_hex_width_failure_does_not_write_bound_output() {
        use crate::conversion::client_encoding::test_support::{Call, with_failure};

        let mut output = [0xcc; 16];
        let mut length = -99;
        let binding = binding(1, SQL_C_CHAR, output.as_mut_ptr().cast(), 16, &mut length);
        let outcome = with_failure(Call::Encode, 0, || unsafe {
            deliver_bound_value(
                &binding,
                &ColumnValues::Bytes(vec![0xab]),
                client_output(12000, false),
            )
        });
        assert_eq!(outcome, RowOutcome::Error(RowIssue::Internal));
        assert_eq!(output, [0xcc; 16]);
        assert_eq!(length, -99);
    }

    #[test]
    fn truncated_narrow_plp_reencode_failure_preserves_prefix_and_drains() {
        use crate::conversion::client_encoding::test_support::{Call, with_failure};
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        for fail in [false, true] {
            let h = TestHandles::with_env_dbc_stmt_encoding(client_output(1252, false).encoding);
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let mut column = ColumnDefinition::new("value", SqlDataType::VarCharMax);
            column.collation = [0x09, 0x04, 0, 0x04, 0];
            let response = QueryResponse::new(
                vec![column, ColumnDefinition::new("following", SqlDataType::Int)],
                vec![Row::new(vec![
                    ColumnValue::VarCharMax(
                        "\u{e9}\u{20ac}Z"
                            .as_bytes()
                            .iter()
                            .map(|byte| vec![*byte])
                            .collect(),
                    ),
                    ColumnValue::Int(42),
                ])],
            );
            let _server =
                crate::test_support::connect_mock_server(dbc, "SELECT narrow_failure", response);
            let sql: Vec<u16> = "SELECT narrow_failure".encode_utf16().collect();
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLExecDirectW(
                        h.stmt,
                        sql.as_ptr(),
                        sql.len().try_into().unwrap(),
                    )
                },
                SQL_SUCCESS
            );
            let mut output = [0xcc_u8; 4];
            let mut length = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLBindCol(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        2,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            let fetch = || unsafe { crate::api::exports::SQLFetch(h.stmt) };
            let rc = if fail {
                with_failure(Call::Encode, 1, fetch)
            } else {
                fetch()
            };
            assert_eq!(
                rc,
                if fail {
                    SQL_ERROR
                } else {
                    SQL_SUCCESS_WITH_INFO
                }
            );
            assert_eq!(output[0], 0xe9);
            assert_eq!(&output[2..], &[0xcc; 2]);
            if !fail {
                assert_eq!(output[1], 0);
                assert_eq!(length, 3);
            }
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let state = stmt.inner.lock().unwrap();
                let expected = if fail {
                    ERR_INTERNAL_CONVERSION
                } else {
                    WARN_STRING_TRUNCATION
                };
                let diagnostic = state.diag_records.last().unwrap();
                assert_eq!(diagnostic.sql_state, expected.state);
                assert!(diagnostic.message.ends_with(expected.text));
            }
            let mut following = 0_i32;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        2,
                        SQL_C_SLONG,
                        (&raw mut following).cast(),
                        4,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(following, 42);
        }
    }

    #[test]
    fn narrow_decoder_finalization_has_no_complete_text_left_to_reencode() {
        use mssql_tds::datatypes::sql_string::ResolvedEncoding;

        let cases: &[(&encoding_rs::Encoding, &[u8])] = &[
            (encoding_rs::UTF_8, b"A\xc3\xa9\xe2\x82"),
            (encoding_rs::SHIFT_JIS, b"A\x82\xa0\x82"),
            (encoding_rs::BIG5, b"A\x88\x62\x88"),
            (encoding_rs::EUC_KR, b"A\xb0\xa1\xb0"),
            (encoding_rs::GBK, b"A\xc4\xe3\x81"),
            (encoding_rs::GB18030, b"A\x81\x30\x81\x30\x81\x30\x81"),
            (encoding_rs::WINDOWS_1252, b"A\xe9\x80"),
            (encoding_rs::WINDOWS_1258, b"A\xea\xec"),
        ];
        for &(encoding, bytes) in cases {
            for end in 0..=bytes.len() {
                let resolved: ResolvedEncoding = encoding.into();
                let mut decoder = resolved.new_decoder_without_bom_handling();
                let mut decoded = Vec::new();
                decode_narrow_into_pending(&mut decoder, &mut decoded, &bytes[..end], false);
                assert!(std::str::from_utf8(&decoded).is_ok());
                decoded.resize(decoder.max_utf8_buffer_length(0).unwrap(), 0);
                let (result, read, written) =
                    decoder.decode_to_utf8_without_replacement(&[], &mut decoded, true);
                assert_ne!(result, encoding_rs::DecoderResult::OutputFull);
                assert_eq!(read, 0);
                assert_eq!(written, 0, "{} at source offset {end}", encoding.name());
            }
        }
    }

    // The live BoundTruncationPreservesOnlyCompletePairs test covers SQL Server.
    // This mock additionally forces the pair across a PLP wire-chunk boundary.
    #[test]
    fn bound_wide_plp_preserves_units_across_wire_chunks() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        const PREFIX: usize = 1;
        const SENTINEL: u16 = 0xCCCC;
        let cases: [(u16, &[u16], bool); 4] = [
            (0xD83D, &[], false),
            (0xD83D, &[0xDE00, 0x42], true),
            (0xD83D, &[0x42, 0x43], false),
            (0xDE00, &[0x42, 0x43], false),
        ];
        let rows = cases
            .iter()
            .map(|(last, tail, _)| {
                let mut first = vec![0x41; PREFIX];
                first.push(*last);
                assert_eq!(first.len() * 2, 4);
                let mut chunks = vec![first];
                if !tail.is_empty() {
                    chunks.push(tail.to_vec());
                }
                Row::new(vec![ColumnValue::NVarCharMax(chunks), ColumnValue::Int(42)])
            })
            .collect();
        let response = QueryResponse::new(
            vec![
                ColumnDefinition::new("", SqlDataType::NVarCharMax),
                ColumnDefinition::new("", SqlDataType::Int),
            ],
            rows,
        );
        // High surrogate, next PLP chunk length, then low surrogate and 'B'.
        let boundary = [0x3D, 0xD8, 4, 0, 0, 0, 0, 0xDE, 0x42, 0];
        let wire = mssql_mock_tds::protocol::build_query_result(&response);
        assert!(wire.windows(boundary.len()).any(|w| w == boundary));

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = crate::test_support::connect_mock_server(dbc, "SELECT raw_units", response);
        let mut state = dbc.inner.lock().unwrap();
        let client = state.wire.client_mut_for_test().unwrap();
        let mut output = vec![SENTINEL; PREFIX + 4];
        let mut indicator = SQL_NULL_DATA;
        let b = binding(
            1,
            SQL_C_WCHAR,
            unsafe { output.as_mut_ptr().add(1).cast() },
            ((PREFIX + 2) * 2) as SqlLen,
            &mut indicator,
        );
        let mut scratch = [0; 4];
        assert_eq!(
            scratch.len(),
            4,
            "each read must end at the wire chunk boundary"
        );
        for _ in 0..2 {
            dbc.runtime
                .block_on(client.execute("SELECT raw_units".to_string(), ()))
                .unwrap();
            for (last, tail, trim_pair) in cases {
                assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
                assert!(matches!(
                    dbc.runtime.block_on(client.read_row_column(0)).unwrap(),
                    CursorColumn::PlpStreaming { .. }
                ));
                let outcome = unsafe {
                    deliver_bound_plp(
                        client,
                        &dbc.runtime,
                        &b,
                        0,
                        0,
                        Some(PlpColumnInfo {
                            wire_encoding: PlpEncoding::Utf16Text,
                            text_encoding: Some(EncodingType::Utf16),
                        }),
                        &mut scratch,
                        TextOutput::UTF8,
                    )
                }
                .unwrap();
                assert_eq!(
                    outcome,
                    if tail.is_empty() {
                        RowOutcome::Success
                    } else {
                        RowOutcome::Info(RowIssue::StringTruncated)
                    }
                );
                assert_eq!(indicator, ((PREFIX + 1 + tail.len()) * 2) as SqlLen);
                assert_eq!(output[0], SENTINEL);
                assert!(output[1..=PREFIX].iter().all(|unit| *unit == 0x41));
                let terminator = if trim_pair {
                    PREFIX + 1
                } else {
                    assert_eq!(output[PREFIX + 1], last);
                    PREFIX + 2
                };
                assert_eq!(output[terminator], 0);
                assert_eq!(output[PREFIX + 3], SENTINEL);
                assert!(matches!(
                    dbc.runtime.block_on(client.read_row_column(1)).unwrap(),
                    CursorColumn::Value {
                        value: ColumnValues::Int(42),
                        ..
                    }
                ));
            }
            assert!(!dbc.runtime.block_on(client.next_row_cursor()).unwrap());
        }
    }

    #[test]
    fn bound_narrow_plp_counts_dbcs_source_held_at_truncation() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        use mssql_tds::token::tokens::SqlCollation;

        for (lcid, lead, trail) in [(0x0411, 0x82, 0xa0), (0x0804, 0xc4, 0xe3)] {
            // The mock's raw-unit PLP carrier supplies A, two DBCS characters, a
            // held lead byte | its trail byte, Z. Override only the converter's
            // encoding metadata; PLP framing is identical for narrow text.
            let first = vec![
                u16::from_le_bytes([b'A', lead]),
                u16::from_le_bytes([trail, lead]),
                u16::from_le_bytes([trail, lead]),
            ];
            let tail = vec![u16::from_le_bytes([trail, b'Z'])];
            let response = QueryResponse::new(
                vec![
                    ColumnDefinition::new("", SqlDataType::NVarCharMax),
                    ColumnDefinition::new("", SqlDataType::Int),
                ],
                vec![Row::new(vec![
                    ColumnValue::NVarCharMax(vec![first, tail]),
                    ColumnValue::Int(42),
                ])],
            );
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let _server = crate::test_support::connect_mock_server(dbc, "SELECT dbcs", response);
            let mut state = dbc.inner.lock().unwrap();
            let client = state.wire.client_mut_for_test().unwrap();
            for (capacity, expected_indicator) in [(1, 8), (2, 9), (4, 9), (7, 10)] {
                dbc.runtime
                    .block_on(client.execute("SELECT dbcs".to_string(), ()))
                    .unwrap();
                assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
                assert!(matches!(
                    dbc.runtime.block_on(client.read_row_column(0)).unwrap(),
                    CursorColumn::PlpStreaming { .. }
                ));
                let mut output = [0xcc_u8; 8];
                let mut indicator = -99;
                let binding = binding(
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    capacity,
                    &mut indicator,
                );
                let mut scratch = [0; 6];
                let outcome = unsafe {
                    deliver_bound_plp(
                        client,
                        &dbc.runtime,
                        &binding,
                        0,
                        0,
                        Some(PlpColumnInfo {
                            wire_encoding: PlpEncoding::SingleByteText,
                            text_encoding: Some(EncodingType::LcidBased(SqlCollation {
                                info: lcid,
                                lcid_language_id: lcid as i32,
                                col_flags: 0,
                                sort_id: 0,
                            })),
                        }),
                        &mut scratch,
                        TextOutput::UTF8,
                    )
                }
                .unwrap();
                assert_eq!(outcome, RowOutcome::Info(RowIssue::StringTruncated));
                assert_eq!(
                    indicator, expected_indicator,
                    "converted prefix + unconverted source"
                );
                assert_eq!(output[capacity as usize], 0xcc);
                if capacity == 1 {
                    assert_eq!(output[0], 0);
                } else if capacity == 7 {
                    let expected = if lcid == 0x0411 { "Aあ\0" } else { "A你\0" };
                    assert_eq!(&output[..5], expected.as_bytes());
                } else {
                    assert_eq!(&output[..2], b"A\0");
                }
                assert!(matches!(
                    dbc.runtime.block_on(client.read_row_column(1)).unwrap(),
                    CursorColumn::Value {
                        value: ColumnValues::Int(42),
                        ..
                    }
                ));
                assert!(!dbc.runtime.block_on(client.next_row_cursor()).unwrap());
            }
        }
    }

    #[test]
    fn bound_wchar_replaces_dangling_gbk_lead_at_end_of_stream() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        use mssql_tds::token::tokens::SqlCollation;

        let response = QueryResponse::new(
            vec![
                ColumnDefinition::new("", SqlDataType::VarCharMax),
                ColumnDefinition::new("", SqlDataType::Int),
            ],
            vec![Row::new(vec![
                ColumnValue::VarCharMax(vec![vec![0xD0]]),
                ColumnValue::Int(42),
            ])],
        );
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = crate::test_support::connect_mock_server(dbc, "SELECT dbcs", response);
        let mut state = dbc.inner.lock().unwrap();
        let client = state.wire.client_mut_for_test().unwrap();
        dbc.runtime
            .block_on(client.execute("SELECT dbcs".to_string(), ()))
            .unwrap();
        assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
        assert!(matches!(
            dbc.runtime.block_on(client.read_row_column(0)).unwrap(),
            CursorColumn::PlpStreaming { .. }
        ));

        let mut output = [0xCCCC_u16; 2];
        let mut indicator = -99;
        let binding = binding(
            1,
            SQL_C_WCHAR,
            output.as_mut_ptr().cast(),
            std::mem::size_of_val(&output) as SqlLen,
            &mut indicator,
        );
        let outcome = unsafe {
            deliver_bound_plp(
                client,
                &dbc.runtime,
                &binding,
                0,
                0,
                Some(PlpColumnInfo {
                    wire_encoding: PlpEncoding::SingleByteText,
                    text_encoding: Some(EncodingType::LcidBased(SqlCollation {
                        info: 0x0804,
                        lcid_language_id: 0x0804,
                        col_flags: 0,
                        sort_id: 0,
                    })),
                }),
                &mut [0; 1],
                TextOutput::UTF8,
            )
        }
        .unwrap();

        assert_eq!(outcome, RowOutcome::Success);
        assert_eq!(indicator, 2);
        assert_eq!(output, [0xFFFD, 0]);
        assert!(matches!(
            dbc.runtime.block_on(client.read_row_column(1)).unwrap(),
            CursorColumn::Value {
                value: ColumnValues::Int(42),
                ..
            }
        ));
    }

    #[test]
    fn bound_narrow_plp_estimates_expanding_tail_without_resuming_output() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        use mssql_tds::token::tokens::SqlCollation;

        // Raw PLP bytes carry CP1252 euros followed by ASCII in a later read.
        // The second euro cannot fit, but a later ASCII byte could fill the gap.
        let response = QueryResponse::new(
            vec![
                ColumnDefinition::new("", SqlDataType::NVarCharMax),
                ColumnDefinition::new("", SqlDataType::Int),
            ],
            vec![Row::new(vec![
                ColumnValue::NVarCharMax(vec![
                    vec![u16::from_le_bytes([0x80, 0x80])],
                    vec![u16::from_le_bytes(*b"ab")],
                    vec![u16::from_le_bytes([0x80, 0x80]); 1_500],
                ]),
                ColumnValue::Int(42),
            ])],
        );
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = crate::test_support::connect_mock_server(dbc, "SELECT euros", response);
        let mut state = dbc.inner.lock().unwrap();
        let client = state.wire.client_mut_for_test().unwrap();
        dbc.runtime
            .block_on(client.execute("SELECT euros".to_string(), ()))
            .unwrap();
        assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
        assert!(matches!(
            dbc.runtime.block_on(client.read_row_column(0)).unwrap(),
            CursorColumn::PlpStreaming { .. }
        ));
        let mut output = [0xcc_u8; 7];
        let mut indicator = -99;
        let binding = binding(
            1,
            SQL_C_CHAR,
            unsafe { output.as_mut_ptr().add(1).cast() },
            5,
            &mut indicator,
        );
        let mut scratch = [0; 2];
        let outcome = unsafe {
            deliver_bound_plp(
                client,
                &dbc.runtime,
                &binding,
                0,
                0,
                Some(PlpColumnInfo {
                    wire_encoding: PlpEncoding::SingleByteText,
                    text_encoding: Some(EncodingType::LcidBased(SqlCollation {
                        info: 0x0409,
                        lcid_language_id: 0x0409,
                        col_flags: 0,
                        sort_id: 0,
                    })),
                }),
                &mut scratch,
                TextOutput::UTF8,
            )
        }
        .unwrap();
        assert_eq!(outcome, RowOutcome::Info(RowIssue::StringTruncated));
        assert_eq!(&output[1..5], b"\xe2\x82\xac\0");
        assert_eq!(output[0], 0xcc);
        assert_eq!(output[6], 0xcc);
        assert_eq!(
            indicator, 3_008,
            "six converted bytes + two ASCII bytes + 3,000 unread euro bytes, not 9,008"
        );
        assert!(matches!(
            dbc.runtime.block_on(client.read_row_column(1)).unwrap(),
            CursorColumn::Value {
                value: ColumnValues::Int(42),
                ..
            }
        ));
        assert!(!dbc.runtime.block_on(client.next_row_cursor()).unwrap());
    }

    thread_local! {
        /// `read_plp_chunk` calls served from the read buffer, and through the runtime.
        static PLP_READS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    }

    pub(super) fn count_plp_read(through_runtime: bool) {
        PLP_READS.with(|reads| {
            let (buffered, runtime) = reads.get();
            reads.set(if through_runtime {
                (buffered, runtime + 1)
            } else {
                (buffered + 1, runtime)
            });
        });
    }

    fn plp_reads() -> (usize, usize) {
        PLP_READS.with(std::cell::Cell::get)
    }

    /// `INT 7, NVARCHAR(MAX) text, VARBINARY(MAX) bytes, INT 42`, with each MAX
    /// value split into wire chunks of at most 4,000 elements.
    fn bound_plp_response(text: &[u16], bytes: &[u8]) -> mssql_mock_tds::QueryResponse {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        QueryResponse::new(
            vec![
                ColumnDefinition::new("id", SqlDataType::Int),
                ColumnDefinition::new("text", SqlDataType::NVarCharMax),
                ColumnDefinition::new("bytes", SqlDataType::VarBinaryMax),
                ColumnDefinition::new("tail", SqlDataType::Int),
            ],
            vec![Row::new(vec![
                ColumnValue::Int(7),
                ColumnValue::NVarCharMax(text.chunks(4_000).map(<[u16]>::to_vec).collect()),
                ColumnValue::VarBinaryMax(bytes.chunks(4_000).map(<[u8]>::to_vec).collect()),
                ColumnValue::Int(42),
            ])],
        )
    }

    fn fetch_bound_plp_row(
        h: TestHandles,
        connect: fn(
            &DbcHandle,
            &str,
            mssql_mock_tds::QueryResponse,
        ) -> crate::test_support::MockServer,
        response: mssql_mock_tds::QueryResponse,
        status: &mut SqlUSmallInt,
        bind: impl FnOnce(SqlHandle),
    ) -> (TestHandles, crate::test_support::MockServer, SqlReturn) {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let server = connect(dbc, "SELECT bound_plp", response);
        let sql: Vec<u16> = "SELECT bound_plp\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                crate::api::exec_direct::sql_exec_direct_w(
                    h.stmt,
                    sql.as_ptr(),
                    crate::api::odbc_types::SQL_NTS as _,
                )
            },
            SQL_SUCCESS
        );
        bind(h.stmt);
        set_row_status_ptr(&h, status);
        PLP_READS.with(|reads| reads.set((0, 0)));
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        (h, server, rc)
    }

    fn bind_ok(
        stmt: SqlHandle,
        column: SqlUSmallInt,
        target: SqlSmallInt,
        value: SqlPointer,
        length: SqlLen,
        indicator: &mut SqlLen,
    ) {
        assert_eq!(
            unsafe { sql_bind_col(stmt, column, target, value, length, indicator) },
            SQL_SUCCESS
        );
    }

    fn text_cycle(units: usize) -> Vec<u16> {
        "abcdefghij".encode_utf16().cycle().take(units).collect()
    }

    /// With row-array size 1 the busy-gate peek parks the next row after
    /// every fetch, so a steady-state fetch both finishes a parked row and
    /// parks the following one. Neither step may allocate.
    #[test]
    #[cfg_attr(miri, ignore = "allocations are not counted under Miri")]
    fn bound_fetch_of_a_parked_row_allocates_nothing() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let rows = (1..=3)
            .map(|row| Row::new(vec![ColumnValue::Int(row), ColumnValue::Int(row * 10)]))
            .collect();
        let response = QueryResponse::new(
            vec![
                ColumnDefinition::new("a", SqlDataType::Int),
                ColumnDefinition::new("b", SqlDataType::Int),
            ],
            rows,
        );
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = crate::test_support::connect_mock_server(dbc, "SELECT parked", response);
        let sql: Vec<u16> = "SELECT parked\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                crate::api::exec_direct::sql_exec_direct_w(
                    h.stmt,
                    sql.as_ptr(),
                    crate::api::odbc_types::SQL_NTS as _,
                )
            },
            SQL_SUCCESS
        );
        let (mut a, mut b) = (0_i32, 0_i32);
        let (mut a_len, mut b_len) = (-99 as SqlLen, -99 as SqlLen);
        bind_ok(h.stmt, 1, SQL_C_SLONG, (&raw mut a).cast(), 4, &mut a_len);
        bind_ok(h.stmt, 2, SQL_C_SLONG, (&raw mut b).cast(), 4, &mut b_len);
        let fetch = || unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };

        assert_eq!(fetch(), SQL_SUCCESS);
        assert_eq!((a, b), (1, 10));
        let (rc, allocations) = allocations_during(fetch);
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!((a, b), (2, 20));
        assert_eq!(allocations, Some(0));
        assert_eq!(fetch(), SQL_SUCCESS);
        assert_eq!((a, b), (3, 30));
        assert_eq!(fetch(), SQL_NO_DATA);
    }

    #[test]
    fn bound_plp_typed_client_text_and_drain_paths_read_buffered_chunks_without_the_runtime() {
        let text: Vec<u16> = "42".encode_utf16().collect();
        // SQL_C_SLONG reads text through the typed loop; on binary it is refused
        // and the value is drained.
        for (column, rc, row_status, expected) in [
            (2, SQL_SUCCESS, SQL_ROW_SUCCESS, 42),
            (3, SQL_ERROR, SQL_ROW_ERROR, 0),
        ] {
            let (mut id, mut value, mut tail) = (0_i32, 0_i32, 0_i32);
            let mut lengths = [-99 as SqlLen; 3];
            let mut status = SQL_ROW_NOROW;
            let [id_len, value_len, tail_len] = &mut lengths;
            let (_h, _server, fetched) = fetch_bound_plp_row(
                TestHandles::with_env_dbc_stmt(),
                crate::test_support::connect_mock_server,
                bound_plp_response(&text, &[1, 2, 3]),
                &mut status,
                |stmt| {
                    bind_ok(stmt, 1, SQL_C_SLONG, (&raw mut id).cast(), 4, id_len);
                    bind_ok(
                        stmt,
                        column,
                        SQL_C_SLONG,
                        (&raw mut value).cast(),
                        4,
                        value_len,
                    );
                    bind_ok(stmt, 4, SQL_C_SLONG, (&raw mut tail).cast(), 4, tail_len);
                },
            );
            assert_eq!((fetched, status), (rc, row_status), "column {column}");
            assert_eq!(plp_reads(), (1, 0), "column {column}");
            assert_eq!((id, value, tail), (7, expected, 42), "column {column}");
        }

        let text_output = client_output(1252, false);
        let (mut id, mut tail) = (0_i32, 0_i32);
        let mut narrow = [0xcc_u8; 8];
        let mut lengths = [-99 as SqlLen; 3];
        let mut status = SQL_ROW_NOROW;
        let [id_len, narrow_len, tail_len] = &mut lengths;
        let (_h, _server, rc) = fetch_bound_plp_row(
            TestHandles::with_env_dbc_stmt_encoding(text_output.encoding),
            crate::test_support::connect_mock_server,
            bound_plp_response(&text_cycle(5), &[1]),
            &mut status,
            |stmt| {
                bind_ok(stmt, 1, SQL_C_SLONG, (&raw mut id).cast(), 4, id_len);
                bind_ok(
                    stmt,
                    2,
                    SQL_C_CHAR,
                    narrow.as_mut_ptr().cast(),
                    8,
                    narrow_len,
                );
                bind_ok(stmt, 4, SQL_C_SLONG, (&raw mut tail).cast(), 4, tail_len);
            },
        );
        assert_eq!((rc, status), (SQL_SUCCESS, SQL_ROW_SUCCESS));
        assert_eq!(plp_reads(), (1, 0));
        assert_eq!((id, tail), (7, 42));
        assert_eq!(lengths, [4, 5, 4]);
        assert_eq!(&narrow[..6], b"abcde\0");
    }
    #[test]
    fn bound_plp_reads_buffered_chunks_without_the_runtime() {
        let text = text_cycle(10);
        let bytes: Vec<u8> = (0..300_u32).map(|i| (i % 251) as u8).collect();
        let (mut id, mut tail) = (0_i32, 0_i32);
        let mut wide = [0xcccc_u16; 16];
        let mut binary = [0xcc_u8; 512];
        let mut lengths = [-99 as SqlLen; 4];
        let mut status = SQL_ROW_NOROW;
        let [id_len, wide_len, binary_len, tail_len] = &mut lengths;
        let (_h, _server, rc) = fetch_bound_plp_row(
            TestHandles::with_env_dbc_stmt(),
            crate::test_support::connect_mock_server,
            bound_plp_response(&text, &bytes),
            &mut status,
            |stmt| {
                bind_ok(stmt, 1, SQL_C_SLONG, (&raw mut id).cast(), 4, id_len);
                bind_ok(stmt, 2, SQL_C_WCHAR, wide.as_mut_ptr().cast(), 32, wide_len);
                bind_ok(
                    stmt,
                    3,
                    SQL_C_BINARY,
                    binary.as_mut_ptr().cast(),
                    512,
                    binary_len,
                );
                bind_ok(stmt, 4, SQL_C_SLONG, (&raw mut tail).cast(), 4, tail_len);
            },
        );

        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(status, SQL_ROW_SUCCESS);
        assert_eq!(
            plp_reads(),
            (2, 0),
            "both values were already in the read buffer"
        );
        assert_eq!((id, tail), (7, 42));
        assert_eq!(lengths, [4, 20, 300, 4]);
        assert_eq!(&wide[..10], text.as_slice());
        assert_eq!(wide[10], 0);
        assert_eq!(&binary[..300], bytes.as_slice());
        assert_eq!(binary[300], 0xcc);
    }

    #[test]
    fn bound_plp_finishes_a_chunk_split_across_packets_through_the_runtime() {
        // The relay sends 4 KiB packets and the read buffer holds two, so an
        // 8 KiB bound chunk is never complete there and must report Pending.
        let text = text_cycle(12_000);
        let bytes: Vec<u8> = (0..20_000_u32).map(|i| (i % 251) as u8).collect();
        let (mut id, mut tail) = (0_i32, 0_i32);
        let mut wide = vec![0xcccc_u16; 12_002];
        let mut binary = vec![0xcc_u8; 20_001];
        let mut lengths = [-99 as SqlLen; 4];
        let mut status = SQL_ROW_NOROW;
        let [id_len, wide_len, binary_len, tail_len] = &mut lengths;
        let (_h, _server, rc) = fetch_bound_plp_row(
            TestHandles::with_env_dbc_stmt(),
            crate::test_support::connect_mock_server_in_packets,
            bound_plp_response(&text, &bytes),
            &mut status,
            |stmt| {
                bind_ok(stmt, 1, SQL_C_SLONG, (&raw mut id).cast(), 4, id_len);
                bind_ok(
                    stmt,
                    2,
                    SQL_C_WCHAR,
                    wide.as_mut_ptr().cast(),
                    24_002,
                    wide_len,
                );
                bind_ok(
                    stmt,
                    3,
                    SQL_C_BINARY,
                    binary.as_mut_ptr().cast(),
                    20_000,
                    binary_len,
                );
                bind_ok(stmt, 4, SQL_C_SLONG, (&raw mut tail).cast(), 4, tail_len);
            },
        );

        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(status, SQL_ROW_SUCCESS);
        // The four full 8 KiB reads always go through the runtime. Each value's
        // last read is buffered only if the relay's next packet has arrived.
        let (buffered, runtime) = plp_reads();
        assert!(
            runtime >= 4 && buffered + runtime == 6,
            "{buffered} buffered, {runtime} runtime"
        );
        assert_eq!((id, tail), (7, 42));
        assert_eq!(lengths, [4, 24_000, 20_000, 4]);
        assert_eq!(&wide[..12_000], text.as_slice());
        assert_eq!(wide[12_000..], [0, 0xcccc]);
        assert_eq!(&binary[..20_000], bytes.as_slice());
        assert_eq!(binary[20_000], 0xcc);
    }

    #[test]
    fn bound_plp_truncation_reports_01004_and_the_full_length_on_both_paths() {
        // A full 8 KiB read spans a chunk header, so it never fits the
        // two-packet read buffer and goes through the runtime; only a value's
        // shorter last read can be buffered. At 10 units that is the only read.
        // At 4,098 units the truncating read pulls in the final packet, which
        // also holds the last four bytes and the terminator. At 12,000 units
        // the last read is buffered only if the relay's final packet has
        // already arrived, which the test does not control.
        for (units, reads) in [
            (10, &[(1, 0)][..]),
            (4_098, &[(1, 1)]),
            (12_000, &[(1, 2), (0, 3)]),
        ] {
            let text = text_cycle(units);
            let (mut id, mut tail) = (0_i32, 0_i32);
            let mut wide = [0xcccc_u16; 5];
            let mut lengths = [-99 as SqlLen; 3];
            let mut status = SQL_ROW_NOROW;
            let [id_len, wide_len, tail_len] = &mut lengths;
            let (h, _server, rc) = fetch_bound_plp_row(
                TestHandles::with_env_dbc_stmt(),
                crate::test_support::connect_mock_server_in_packets,
                bound_plp_response(&text, &[1]),
                &mut status,
                |stmt| {
                    bind_ok(stmt, 1, SQL_C_SLONG, (&raw mut id).cast(), 4, id_len);
                    // Room for three units and the terminator.
                    bind_ok(stmt, 2, SQL_C_WCHAR, wide.as_mut_ptr().cast(), 8, wide_len);
                    bind_ok(stmt, 4, SQL_C_SLONG, (&raw mut tail).cast(), 4, tail_len);
                },
            );

            assert_eq!(rc, SQL_SUCCESS_WITH_INFO, "{units} units");
            assert_eq!(last_state(&h), SQLSTATE_01004);
            assert_eq!(status, SQL_ROW_SUCCESS_WITH_INFO);
            let actual = plp_reads();
            assert!(reads.contains(&actual), "{units} units: {actual:?}");
            assert_eq!((id, tail), (7, 42), "the rest of the value was drained");
            assert_eq!(lengths, [4, units as SqlLen * 2, 4]);
            assert_eq!(wide, [0x61, 0x62, 0x63, 0, 0xcccc]);
        }
    }

    /// The `uniqueidentifier` SQL type, the only default-resolved target wide
    /// enough to overrun a plausibly-sized application slot.
    fn guid_columns(n: usize) -> Vec<SqlSmallInt> {
        vec![SQL_GUID; n]
    }

    #[test]
    fn buffered_row_discards_each_leading_slot_once() {
        let mut reusable = None;
        let mut row = BufferedGetDataRow::empty(&mut reusable, 4);
        row.values = vec![
            Some(ColumnValues::Int(1)),
            Some(ColumnValues::Int(2)),
            Some(ColumnValues::Int(3)),
            None,
        ];

        row.discard_before(1);
        row.values[0] = Some(ColumnValues::Int(99));
        row.discard_before(2);

        assert_eq!(row.values[0], Some(ColumnValues::Int(99)));
        assert_eq!(row.values[1], None);
        assert_eq!(row.values[2], Some(ColumnValues::Int(3)));
        assert_eq!(row.consumed, 2);
    }

    #[test]
    fn buffered_row_reuses_matching_string_storage() {
        let mut reusable = None;
        let mut row = BufferedGetDataRow::empty(&mut reusable, 1);
        let mut bytes = Vec::with_capacity(32);
        bytes.extend_from_slice(b"existing");
        row.values[0] = Some(ColumnValues::String(SqlString::new(
            bytes,
            EncodingType::Utf8,
        )));
        let original = match row.values[0].as_ref().unwrap() {
            ColumnValues::String(value) => value.bytes.as_ptr(),
            value => panic!("unexpected value: {value:?}"),
        };

        row.write_string(0, Cow::Borrowed(b"new"), EncodingType::Utf8);

        let value = match row.values[0].as_ref().unwrap() {
            ColumnValues::String(value) => value,
            value => panic!("unexpected value: {value:?}"),
        };
        assert_eq!(value.bytes, b"new");
        assert_eq!(value.bytes.as_ptr(), original);
    }

    #[test]
    fn reused_buffered_row_captures_every_value_kind() {
        let mut reusable = Some(BufferedGetDataRow {
            values: vec![Some(ColumnValues::Int(99))],
            variant_bases: vec![Some(TdsDataType::Int4)],
            consumed: 1,
            wire_deferred: true,
        });
        let mut row = BufferedGetDataRow::empty(&mut reusable, 24);
        let decimal = DecimalParts::new(true, 18, 4, 1_234_500);
        let date = SqlDate::create(0).unwrap();
        let time = SqlTime {
            time_nanoseconds: 0,
            scale: 7,
        };
        let datetime = SqlDateTime { days: 1, time: 2 };
        let smalldatetime = SqlSmallDateTime { days: 3, time: 4 };
        let datetime2 = SqlDateTime2 {
            days: 0,
            time: time.clone(),
        };
        let datetimeoffset = SqlDateTimeOffset {
            datetime2: datetime2.clone(),
            offset: 90,
        };
        let money = SqlMoney::from((5, 6));
        let smallmoney = SqlSmallMoney::from(7);
        let uuid = Uuid::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
        let xml = SqlXml::from("<x/>".to_string());
        let json = SqlJson::new(br#"{"x":1}"#.to_vec());
        let vector = SqlVector::try_from_f32(vec![1.0, 2.0]).unwrap();

        row.write_null(0);
        row.write_variant_base_type(1, TdsDataType::Int4);
        row.write_bool(1, true);
        row.write_u8(2, 2);
        row.write_i16(3, -3);
        row.write_i32(4, -4);
        row.write_i64(5, -5);
        row.write_f32(6, 6.5);
        row.write_f64(7, -7.5);
        row.write_string(8, Cow::Borrowed(b"text"), EncodingType::Utf8);
        row.write_bytes(9, Cow::Borrowed(b"bytes"));
        row.write_decimal(10, decimal);
        row.write_numeric(11, decimal);
        row.write_date(12, date.clone());
        row.write_time(13, time.clone());
        row.write_datetime(14, datetime.clone());
        row.write_smalldatetime(15, smalldatetime.clone());
        row.write_datetime2(16, datetime2.clone());
        row.write_datetimeoffset(17, datetimeoffset.clone());
        row.write_money(18, money.clone());
        row.write_smallmoney(19, smallmoney.clone());
        row.write_uuid(20, uuid);
        row.write_xml(21, xml.clone());
        row.write_json(22, json.clone());
        row.write_vector(23, vector.clone());
        row.end_row();

        assert_eq!(
            row.values,
            vec![
                Some(ColumnValues::Null),
                Some(ColumnValues::Bit(true)),
                Some(ColumnValues::TinyInt(2)),
                Some(ColumnValues::SmallInt(-3)),
                Some(ColumnValues::Int(-4)),
                Some(ColumnValues::BigInt(-5)),
                Some(ColumnValues::Real(6.5)),
                Some(ColumnValues::Float(-7.5)),
                Some(ColumnValues::String(SqlString::new(
                    b"text".to_vec(),
                    EncodingType::Utf8,
                ))),
                Some(ColumnValues::Bytes(b"bytes".to_vec())),
                Some(ColumnValues::Decimal(decimal)),
                Some(ColumnValues::Numeric(decimal)),
                Some(ColumnValues::Date(date)),
                Some(ColumnValues::Time(time)),
                Some(ColumnValues::DateTime(datetime)),
                Some(ColumnValues::SmallDateTime(smalldatetime)),
                Some(ColumnValues::DateTime2(datetime2)),
                Some(ColumnValues::DateTimeOffset(datetimeoffset)),
                Some(ColumnValues::Money(money)),
                Some(ColumnValues::SmallMoney(smallmoney)),
                Some(ColumnValues::Uuid(uuid)),
                Some(ColumnValues::Xml(xml)),
                Some(ColumnValues::Json(json)),
                Some(ColumnValues::Vector(vector)),
            ]
        );
        assert_eq!(row.variant_bases[1], Some(TdsDataType::Int4));
        assert_eq!(row.consumed, 0);
        assert!(!row.wire_deferred);
    }

    #[test]
    fn deferred_columns_drop_recycled_row_data() {
        let mut reusable = None;
        let mut row = BufferedGetDataRow::empty(&mut reusable, 8);
        for col in 6..8 {
            row.values[col] = Some(ColumnValues::String(SqlString::new(
                b"previous result".to_vec(),
                EncodingType::Utf8,
            )));
        }
        row.variant_bases[6] = Some(TdsDataType::VarBinary);
        row.variant_bases[7] = Some(TdsDataType::NVarChar);
        reusable = Some(row);

        let mut next = BufferedGetDataRow::empty(&mut reusable, 8);
        next.values[5] = Some(ColumnValues::Int(42));
        next.defer_from(6);

        assert_eq!(next.values[5], Some(ColumnValues::Int(42)));
        assert_eq!(next.values[6], None);
        assert_eq!(next.values[7], None);
        assert_eq!(next.variant_bases[6], None);
        assert_eq!(next.variant_bases[7], None);
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let rc = unsafe { sql_fetch_scroll(ptr::null_mut(), SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_INVALID_HANDLE);
    }

    // ---- JSON and vector binding checks ------------------------------------

    /// Opens a cursor on `columns` through `begin_result_set`, the path that
    /// derives `result_has_json_or_vector`, with `rows` of ints on the wire.
    fn stmt_on_columns(
        h: &TestHandles,
        columns: Vec<mssql_tds::query::metadata::ColumnMetadata>,
        rows: Vec<Vec<i32>>,
    ) {
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(columns);
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(rows);
        dbc.runtime
            .block_on(client.execute("SELECT rows".to_string(), ()))
            .unwrap();
        let mut state = dbc.inner.lock().unwrap();
        state.wire.put_client_for_test(client);
        state.wire.set_owner_for_test(Some(h.stmt));
    }

    #[test]
    fn json_column_bound_to_a_typed_target_fails_the_fetch_with_07006() {
        use mssql_tds::datatypes::sqldatatypes::TypeInfo;
        let h = TestHandles::with_env_dbc_stmt();
        let mut columns = int_columns(1);
        columns[0].data_type = TdsDataType::Json;
        columns[0].type_info = TypeInfo::partial_len(TdsDataType::Json, 0, None).unwrap();
        stmt_on_columns(&h, columns, vec![vec![7]]);
        let mut value = -1_i32;
        let mut indicator: SqlLen = -7;
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&raw mut value).cast(),
                    0,
                    &raw mut indicator,
                )
            },
            SQL_SUCCESS
        );

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_ERROR
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_RESTRICTED_DATA_TYPE,
        );
        assert_eq!((value, indicator), (-1, -7));
    }

    /// The result has no vector column, so only the binding can reveal this
    /// 07006 before the row is read: a check gated on result metadata alone
    /// would consume the row and fail it during delivery instead.
    #[test]
    fn vector_target_on_a_non_vector_column_fails_the_fetch_with_07006() {
        use crate::api::odbc_types::SqlSsVectorLayout;
        use crate::conversion::vector::buffer_size;
        let h = TestHandles::with_env_dbc_stmt();
        stmt_on_columns(&h, int_columns(1), vec![vec![7]]);
        let mut elements = [99.0f32; 3];
        let mut header = SqlSsVectorLayout {
            dimensions: -1,
            base_type: -1,
            data: elements.as_mut_ptr(),
        };
        let mut indicator: SqlLen = -7;
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SS_VECTOR,
                    (&raw mut header).cast(),
                    buffer_size(3) as SqlLen,
                    &raw mut indicator,
                )
            },
            SQL_SUCCESS
        );

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_ERROR
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_RESTRICTED_DATA_TYPE,
        );
        assert_eq!((header.dimensions, indicator), (-1, -7));

        // Rejected before the row was read, so it is still there to fetch.
        let mut value = 0_i32;
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&raw mut value).cast(),
                    0,
                    &raw mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(value, 7);
    }

    #[test]
    fn undersized_vector_binding_fails_the_row_with_22027() {
        use crate::api::odbc_types::SqlSsVectorLayout;
        use crate::api::sqlstate::ERR_VECTOR_BUFFER_SIZE;
        use crate::conversion::vector::{buffer_size, vector_column};
        use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
        let h = TestHandles::with_env_dbc_stmt();
        stmt_on_columns(
            &h,
            vec![vector_column(3, VectorBaseType::Float32)],
            vec![vec![7]],
        );
        let mut elements = [99.0f32; 2];
        let mut header = SqlSsVectorLayout {
            dimensions: -1,
            base_type: -1,
            data: elements.as_mut_ptr(),
        };
        let mut indicator: SqlLen = -7;
        let mut status = SQL_ROW_NOROW;
        set_row_status_ptr(&h, &raw mut status);
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SS_VECTOR,
                    (&raw mut header).cast(),
                    buffer_size(2) as SqlLen,
                    &raw mut indicator,
                )
            },
            SQL_SUCCESS
        );

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_ERROR
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_VECTOR_BUFFER_SIZE,
        );
        assert_eq!(status, SQL_ROW_ERROR);
        assert_eq!(
            (header.dimensions, indicator, elements),
            (-1, -7, [99.0; 2])
        );
    }

    #[test]
    fn result_json_or_vector_flag_follows_every_metadata_transition() {
        use crate::conversion::vector::vector_column;
        use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        let mut mixed = int_columns(1);
        mixed.push(vector_column(2, VectorBaseType::Float16));
        state.begin_batch(mixed);
        assert!(state.result_has_json_or_vector);
        state.begin_result_set(int_columns(2));
        assert!(!state.result_has_json_or_vector);
        state.begin_result_set(vec![vector_column(2, VectorBaseType::Float32)]);
        assert!(state.result_has_json_or_vector);
        state.clear_result_metadata();
        assert!(!state.result_has_json_or_vector);
    }

    // ---- SQL_ATTR_MAX_ROWS ------------------------------------------------

    /// Builds a statement whose cursor is open on a one-column result set that
    /// has already yielded `rows_returned` rows under a `max_rows` cap.
    fn stmt_at_max_rows(h: &TestHandles, max_rows: SqlULen, rows_returned: SqlULen) {
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens};

        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut stmt_state = stmt_handle.inner.lock().unwrap();
            stmt_state.set_state(STMT_STATE_CURSOR_OPEN);
            stmt_state.begin_result_set(int_columns(1));
            stmt_state.max_rows = max_rows;
            stmt_state.rows_returned = rows_returned;
            // A statement that has already returned rows is positioned on the
            // last one, which is what makes the cutoff's row-stream reset
            // observable rather than vacuously true.
            stmt_state.row_positioned = rows_returned > 0;
        }

        let dbc_handle = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut dbc_state = dbc_handle.inner.lock().unwrap();
        dbc_state
            .wire
            .put_client_for_test(tds_client_from_tokens(vec![done_no_more()]));
        dbc_state.wire.set_owner_for_test(Some(h.stmt));
    }

    /// The cap is reached, so the fetch must report end-of-data *without*
    /// pulling a row — the scripted client holds no rows, so a fetch that got
    /// past the cutoff would fail rather than silently pass.
    #[test]
    fn fetch_at_max_rows_returns_no_data_without_pulling() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_at_max_rows(&h, 3, 3);

        let mut rows_fetched: SqlULen = 99;
        set_rows_fetched_ptr(&h, &mut rows_fetched);

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_NO_DATA
        );
        assert_eq!(rows_fetched, 0, "the cutoff still reports its rowset size");

        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let stmt_state = stmt_handle.inner.lock().unwrap();
        assert!(stmt_state.diag_records.is_empty(), "cap is not an error");
        // The cursor stays open and the connection stays busy on this statement
        // so the rest of the result set can still be drained.
        assert!(stmt_state.has_state(STMT_STATE_CURSOR_OPEN));
        // Measured on msodbcsql: past the cap the previous row stops being
        // readable, so SQL_ATTR_ROW_NUMBER and SQLGetData both answer 24000 —
        // the same state as the natural end of a result set.
        assert!(!stmt_state.row_positioned);
        drop(stmt_state);

        let dbc_handle = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let dbc_state = dbc_handle.inner.lock().unwrap();
        assert!(dbc_state.wire.client().is_some());
        assert_eq!(dbc_state.wire.statement_owner(), Some(h.stmt));
    }

    /// One row below the cap the cutoff must not fire, so the fetch reaches the
    /// wire. Asserted through the connection hand-back rather than the return
    /// code: the cap path is the only one that leaves the statement owning the
    /// connection, so `active_stmt` distinguishes the two paths without
    /// depending on what the scripted result happens to answer.
    #[test]
    fn fetch_below_max_rows_is_not_cut_off() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_at_max_rows(&h, 3, 2);

        unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };

        let dbc_handle = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let dbc_state = dbc_handle.inner.lock().unwrap();
        assert_eq!(
            dbc_state.wire.statement_owner(),
            None,
            "the fetch reached the client rather than being cut off"
        );
    }

    /// `SQL_ATTR_MAX_ROWS = 0` is the ODBC default and means unlimited, so a
    /// row count far above it must not be treated as having reached a cap.
    #[test]
    fn fetch_with_max_rows_zero_is_unlimited() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_at_max_rows(&h, 0, 1000);

        unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };

        let dbc_handle = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let dbc_state = dbc_handle.inner.lock().unwrap();
        assert_eq!(
            dbc_state.wire.statement_owner(),
            None,
            "the fetch reached the client rather than being cut off"
        );
    }

    /// The cap truncates a rowset rather than rounding to a rowset boundary.
    /// Measured against msodbcsql: a cap of 5 with `SQL_ATTR_ROW_ARRAY_SIZE = 4`
    /// over a 20-row result yields 4 rows, then 1, then SQL_NO_DATA.
    #[test]
    fn the_cap_truncates_a_rowset_rather_than_rounding_it() {
        // Unlimited leaves the whole rowset available however many rows have
        // already gone out.
        assert_eq!(row_budget(0, 1000, 4), 4);
        // Well inside the cap the rowset is untouched.
        assert_eq!(row_budget(20, 0, 4), 4);
        assert_eq!(row_budget(8, 4, 4), 4);
        // The cap lands inside the rowset, so the fetch is cut short.
        assert_eq!(row_budget(5, 4, 4), 1);
        assert_eq!(row_budget(6, 4, 4), 2);
        assert_eq!(row_budget(3, 0, 4), 3);
        // A cap already spent yields nothing; `max_rows_reached` short-circuits
        // before this, so the budget only has to stay total, not underflow.
        assert_eq!(row_budget(5, 5, 4), 0);
        assert_eq!(row_budget(5, 9, 4), 0);
    }

    /// msodbcsql validates every binding's conversion before reading a row, so
    /// an `int` column bound as `SQL_C_SS_VECTOR` fails each call without
    /// advancing (`sqlccurs.cpp:1453`). An undersized vector buffer is checked
    /// per row before the read: that row fails, nothing is written, and the
    /// cursor moves on (`:1643`). Both hold for NULL rows, which carry no value
    /// to check. A `SQL_C_DEFAULT` binding skips the metadata check, as in
    /// msodbcsql, which tests the C type as bound: its rows reach the per-row
    /// conversion, which refuses these scripted `int` values with `07006`.
    #[test]
    fn vector_bindings_are_checked_from_column_metadata_before_each_row() {
        use crate::api::odbc_types::{SQL_C_SS_VECTOR, SQL_ROW_ERROR};
        use crate::conversion::vector::vector_column;
        use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
        for (vector_column_bound, target) in [
            (false, SQL_C_SS_VECTOR),
            (true, SQL_C_SS_VECTOR),
            (true, SQL_C_DEFAULT),
        ] {
            let undersized_vector = vector_column_bound && target == SQL_C_SS_VECTOR;
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let mut value = [0xcc_u8; 16];
            let mut indicator: SqlLen = -7;
            let mut status = SQL_ROW_NOROW;
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let columns = if vector_column_bound {
                vec![vector_column(3, VectorBaseType::Float32)]
            } else {
                int_columns(1)
            };
            {
                let mut state = stmt.inner.lock().unwrap();
                state.set_state(STMT_STATE_CURSOR_OPEN);
                state.begin_result_set(columns);
                set_row_status_ptr(&h, &mut status);
            }
            assert_eq!(
                unsafe {
                    sql_bind_col(
                        h.stmt,
                        1,
                        target,
                        value.as_mut_ptr().cast(),
                        value.len() as SqlLen,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let mut client = tds_client_from_int_rows(vec![vec![10], vec![20]]);
            dbc.runtime
                .block_on(client.execute("SELECT rows".to_string(), ()))
                .unwrap();
            {
                let mut state = dbc.inner.lock().unwrap();
                state.wire.put_client_for_test(client);
                state.wire.set_owner_for_test(Some(h.stmt));
            }

            let expected_state = if undersized_vector {
                *b"22027"
            } else {
                *b"07006"
            };
            // A per-row failure consumes the row; the upfront conversion check
            // does not.
            let consumes_rows = vector_column_bound;
            for call in 0..3 {
                let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
                if consumes_rows && call == 2 {
                    assert_eq!(rc, SQL_NO_DATA, "two rows were consumed");
                    break;
                }
                assert_eq!(rc, SQL_ERROR, "{target} call {call}");
                assert_eq!(
                    stmt.inner.lock().unwrap().diag_records[0].sql_state,
                    expected_state,
                    "{target} call {call}"
                );
                assert_eq!(indicator, -7, "call {call}: nothing is written");
                assert_eq!(value, [0xcc; 16], "call {call}");
                if consumes_rows {
                    assert_eq!(status, SQL_ROW_ERROR, "call {call}");
                }
            }
        }
    }

    #[test]
    fn variant_vector_bindings_defer_validation_until_a_value_is_read() {
        use crate::api::odbc_types::SQL_C_SS_VECTOR;
        use mssql_tds::datatypes::sqldatatypes::TypeInfo;
        use mssql_tds::test_client_support::col_metadata;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut columns = int_columns(1);
        columns[0].data_type = TdsDataType::SsVariant;
        columns[0].type_info = TypeInfo::var_len(TdsDataType::SsVariant, 8016).unwrap();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client =
            tds_client_from_tokens(vec![col_metadata(columns.clone()), done_select_no_more()]);
        dbc.runtime
            .block_on(client.execute("SELECT CAST(NULL AS sql_variant) WHERE 1=0".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(columns);
        }
        let mut output = [0xcc_u8; 16];
        let mut indicator = -7;
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SS_VECTOR,
                    output.as_mut_ptr().cast(),
                    output.len() as SqlLen,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_NO_DATA
        );
        assert_eq!(indicator, -7);
        assert_eq!(output, [0xcc; 16]);

        let ard = unsafe { handle_from_raw::<crate::handles::DescHandle>(h.ard()) };
        let binding = ColumnBinding::from_record(1, &ard.inner.lock().unwrap().records[0]).unwrap();
        assert_eq!(
            unsafe { deliver_bound(&binding, 0, 0, &ColumnValues::Null, TextOutput::UTF8) },
            RowOutcome::Success
        );
        assert_eq!(indicator, SQL_NULL_DATA);
        assert_eq!(
            unsafe { deliver_bound(&binding, 0, 0, &ColumnValues::Int(42), TextOutput::UTF8) },
            RowOutcome::Error(RowIssue::Restricted)
        );
        assert_eq!(indicator, SQL_NULL_DATA);
        assert_eq!(output, [0xcc; 16]);
    }

    #[test]
    fn max_rows_bounds_the_whole_row_dispatch_loop() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut values = [0_i32; 4];
        let mut indicators = [0 as SqlLen; 4];
        let mut statuses = [SQL_ROW_NOROW; 4];
        let mut rows_fetched = 0;
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(1));
            state.max_rows = 5;
            state.rows_returned = 4;
            set_rows_fetched_ptr(&h, &mut rows_fetched);
            set_row_status_ptr(&h, statuses.as_mut_ptr());
        }
        set_row_array_size(&h, 4);
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    values.as_mut_ptr().cast(),
                    0,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10], vec![20], vec![30]]);
        dbc.runtime
            .block_on(client.execute("SELECT buffered rows".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(rows_fetched, 1);
        assert_eq!(values, [10, 0, 0, 0]);
        assert_eq!(
            statuses,
            [SQL_ROW_SUCCESS, SQL_ROW_NOROW, SQL_ROW_NOROW, SQL_ROW_NOROW]
        );
        assert_eq!(stmt.inner.lock().unwrap().rows_returned, 5);

        {
            let mut state = stmt.inner.lock().unwrap();
            state.max_rows = 0;
            state.rows_returned = 0;
        }
        set_row_array_size(&h, 1);
        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(
            values[0], 20,
            "the capped fetch consumed only the first row"
        );
    }

    #[test]
    fn partial_binding_uses_the_column_cursor_path() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 0_i32;
        let mut indicator = 0;
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(2));
        }
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10, 20]]);
        dbc.runtime
            .block_on(client.execute("SELECT partial binding".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(value, 10);
        assert_eq!(indicator, 4);

        let mut second = 0_i32;
        let mut second_indicator = 0;
        assert_eq!(
            unsafe {
                crate::api::get_data::sql_get_data(
                    h.stmt,
                    2,
                    SQL_C_SLONG,
                    (&mut second as *mut i32).cast(),
                    0,
                    &mut second_indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(second, 20);
        assert_eq!(second_indicator, 4);
    }

    fn mixed_lob_stmt(h: &TestHandles, rows: Vec<Vec<i32>>) {
        h.mark_dbc_connected();
        let prefix_columns = rows.first().map_or(0, Vec::len);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(mixed_lob_columns(prefix_columns));
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_mixed_lob_prefix_rows(rows);
        dbc.runtime
            .block_on(client.execute("SELECT mixed LOB row".to_string(), ()))
            .unwrap();
        let mut state = dbc.inner.lock().unwrap();
        state.wire.put_client_for_test(client);
        state.wire.set_owner_for_test(Some(h.stmt));
    }

    #[test]
    fn fetch_captures_inline_prefix_and_defers_lob() {
        let h = TestHandles::with_env_dbc_stmt();
        mixed_lob_stmt(&h, vec![vec![10, 20]]);

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        let row = state.buffered_get_data_row.as_ref().unwrap();
        assert_eq!(
            row.values,
            vec![
                Some(ColumnValues::Int(10)),
                Some(ColumnValues::Int(20)),
                None
            ]
        );
        assert_eq!(state.current_row_last_col, 0);
    }

    #[test]
    fn fetch_clears_recycled_value_when_lob_remains_deferred() {
        let h = TestHandles::with_env_dbc_stmt();
        mixed_lob_stmt(&h, vec![vec![10, 20, 30, 40, 50, 60, 70]]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.spare_get_data_row = Some(BufferedGetDataRow {
                values: vec![
                    Some(ColumnValues::Int(-1)),
                    Some(ColumnValues::Int(-2)),
                    Some(ColumnValues::Int(-3)),
                    Some(ColumnValues::Int(-4)),
                    Some(ColumnValues::Int(-5)),
                    Some(ColumnValues::Int(-6)),
                    Some(ColumnValues::Int(-7)),
                    Some(ColumnValues::String(SqlString::new(
                        b"previous result".to_vec(),
                        EncodingType::Utf16,
                    ))),
                ],
                variant_bases: vec![None; 8],
                consumed: 0,
                wire_deferred: false,
            });
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );

        let state = stmt.inner.lock().unwrap();
        let row = state.buffered_get_data_row.as_ref().unwrap();
        assert_eq!(row.values[0], Some(ColumnValues::Int(10)));
        assert_eq!(row.values[6], Some(ColumnValues::Int(70)));
        assert_eq!(row.values[7], None);
    }

    #[test]
    fn leading_lob_bypasses_prefix_buffering() {
        let h = TestHandles::with_env_dbc_stmt();
        mixed_lob_stmt(&h, vec![vec![]]);

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stmt.inner.lock().unwrap().buffered_get_data_row.is_none());
    }

    #[test]
    fn bound_and_multi_row_fetches_bypass_prefix_buffering() {
        let bound = TestHandles::with_env_dbc_stmt();
        mixed_lob_stmt(&bound, vec![vec![10, 20]]);
        let mut value = 0_i32;
        let mut indicator = 0;
        let bound_stmt = unsafe { handle_from_raw::<StmtHandle>(bound.stmt) };
        assert_eq!(
            unsafe {
                sql_bind_col(
                    bound.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_fetch_scroll(bound.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(value, 10);
        assert!(
            bound_stmt
                .inner
                .lock()
                .unwrap()
                .buffered_get_data_row
                .is_none()
        );

        let multi = TestHandles::with_env_dbc_stmt();
        mixed_lob_stmt(&multi, vec![vec![10, 20], vec![30, 40]]);
        let multi_stmt = unsafe { handle_from_raw::<StmtHandle>(multi.stmt) };
        set_row_array_size(&multi, 2);
        assert_eq!(
            unsafe { sql_fetch_scroll(multi.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert!(
            multi_stmt
                .inner
                .lock()
                .unwrap()
                .buffered_get_data_row
                .is_none()
        );
    }

    #[test]
    fn terminal_fetch_invalidates_fetch_buffered_get_data_row() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(2));
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10, 17]]);
        dbc.runtime
            .block_on(client.execute("SELECT buffered row".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );

        let mut value = 0_i32;
        let mut indicator = 0;
        assert_eq!(
            unsafe {
                crate::api::get_data::sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 10);

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_NO_DATA
        );

        value = 0;
        assert_eq!(
            unsafe {
                crate::api::get_data::sql_get_data(
                    h.stmt,
                    2,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        assert_eq!(value, 0, "the stale buffered value must not be replayed");
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.last().unwrap().sql_state, SQLSTATE_24000);
        assert!(!state.row_positioned);
        assert!(state.buffered_get_data_row.is_none());
        drop(state);
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
    }

    #[test]
    fn fetch_reuses_binding_storage_but_rereads_descriptor_changes() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(1));
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10], vec![20], vec![30]]);
        dbc.runtime
            .block_on(client.execute("SELECT rebound rows".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }
        let mut first = 0_i32;
        let mut second = 0_i32;
        let mut length: SqlLen = 0;
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut first as *mut i32).cast(),
                    4,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!((first, length), (10, 4));
        let allocation = {
            let state = stmt.inner.lock().unwrap();
            assert!(state.fetch_bindings.is_empty());
            assert!(state.fetch_bindings.capacity() >= 1);
            state.fetch_bindings.as_ptr()
        };
        assert_eq!(
            unsafe {
                crate::api::set_desc_field::sql_set_desc_field_w(
                    h.ard(),
                    1,
                    SQL_DESC_DATA_PTR as SqlSmallInt,
                    (&mut second as *mut i32).cast(),
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!((first, second), (10, 20));
        assert_eq!(
            stmt.inner.lock().unwrap().fetch_bindings.as_ptr(),
            allocation
        );
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!((first, second), (10, 20));
        let state = stmt.inner.lock().unwrap();
        assert!(state.fetch_bindings.is_empty());
        assert_eq!(state.fetch_bindings.as_ptr(), allocation);
    }

    #[test]
    fn default_binding_resolves_from_current_result_metadata() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut values = [0_i32; 2];
        let mut indicators = [0 as SqlLen; 2];
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(1));
        }
        set_row_array_size(&h, 2);
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_DEFAULT,
                    values.as_mut_ptr().cast(),
                    0,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10], vec![20]]);
        dbc.runtime
            .block_on(client.execute("SELECT default binding".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(values, [10, 20]);
        assert_eq!(indicators, [4, 4]);
        // The ARD record keeps the placeholder: resolution happens on the
        // fetch's own snapshot, so a later result set resolves it again.
        let ard = unsafe { handle_from_raw::<DescHandle>(h.ard()) };
        let stored = ColumnBinding::all_from_ard_state(&ard.inner.lock().unwrap());
        assert_eq!(
            stored[0].target_type, SQL_C_DEFAULT,
            "the persistent binding must be resolved again for later result sets"
        );
    }

    /// The descriptor API is a second door into `resolve_default_bindings`, and
    /// it reaches the fetch loop by a different route than `SQLBindCol`:
    /// `set_type` writes `SQL_C_DEFAULT` straight onto the ARD record (it is in
    /// `is_valid_c_type` and `canonical_c_type` leaves it alone), and
    /// `ColumnBinding::from_record` keys "bound" off a non-null `SQL_DESC_DATA_PTR`
    /// rather than the concise type.
    ///
    /// Before this, the two doors disagreed: `SQLBindCol` refused `SQL_C_DEFAULT`
    /// with `HY003` while the descriptor route accepted it and then failed every
    /// row with `HYC00`. Both now resolve identically, which is the
    /// bind/descriptor equivalence AB#47437 is built on.
    #[test]
    fn a_default_binding_set_through_the_descriptor_api_also_resolves() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut values = [0_i32; 2];
        let mut indicators = [0 as SqlLen; 2];
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(1));
        }
        set_row_array_size(&h, 2);

        // Bind column 1 entirely through SQLSetDescField, never SQLBindCol.
        // The descriptor API exposes SQL_DESC_INDICATOR_PTR and
        // SQL_DESC_OCTET_LENGTH_PTR separately, where SQLBindCol's single
        // StrLen_or_Ind argument feeds both; the length is reported through the
        // latter, so a faithful equivalent has to set both.
        let ard = h.ard();
        for (field, value) in [
            (
                SQL_DESC_CONCISE_TYPE,
                SQL_C_DEFAULT as isize as crate::api::odbc_types::SqlPointer,
            ),
            (SQL_DESC_DATA_PTR, values.as_mut_ptr().cast()),
            (SQL_DESC_INDICATOR_PTR, indicators.as_mut_ptr().cast()),
            (SQL_DESC_OCTET_LENGTH_PTR, indicators.as_mut_ptr().cast()),
        ] {
            assert_eq!(
                unsafe {
                    crate::api::set_desc_field::sql_set_desc_field_w(
                        ard,
                        1,
                        field as SqlSmallInt,
                        value,
                        0,
                    )
                },
                SQL_SUCCESS,
                "field {field}"
            );
        }

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10], vec![20]]);
        dbc.runtime
            .block_on(client.execute("SELECT descriptor default binding".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(values, [10, 20]);
        assert_eq!(indicators, [4, 4]);
    }

    /// After `SQLSetStmtAttrW` reassociates the ARD, `SQLFetchScroll` must
    /// deliver into the buffer bound on the *new* explicit descriptor, not
    /// the implicit one it replaced.
    #[test]
    fn fetch_scroll_reads_through_a_reassociated_ard() {
        let mut h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let explicit_ard = h.alloc_explicit_desc();
        assert_eq!(
            unsafe {
                crate::api::set_stmt_attr::sql_set_stmt_attr_w(
                    h.stmt,
                    crate::api::odbc_types::SQL_ATTR_APP_ROW_DESC,
                    explicit_ard as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );

        let mut value = 0_i32;
        let mut indicator = 0;
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(1));
        }
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![42]]);
        dbc.runtime
            .block_on(client.execute("SELECT reassociated ard".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(value, 42, "the fetch must read the reassociated ARD");
        assert_eq!(indicator, 4);

        let implicit = unsafe { handle_from_raw::<DescHandle>(h.ard()) };
        assert_eq!(
            implicit.inner.lock().unwrap().records.len(),
            0,
            "the implicit ARD it replaced must never have been bound"
        );
    }

    /// The resolver is shared with `SQLBindParameter`, so its two deliberate
    /// deviations from msodbcsql reach the fetch path as well: a wide column
    /// resolves to `SQL_C_WCHAR` and a GUID column to `SQL_C_GUID`, where
    /// msodbcsql resolves both to its ANSI `SQL_C_CHAR`.
    #[test]
    fn default_bindings_resolve_wide_and_guid_columns_to_typed_targets() {
        let mut bindings: Vec<ColumnBinding> = (1..=3)
            .map(|col| binding(col, SQL_C_DEFAULT, ptr::null_mut(), 64, ptr::null_mut()))
            .collect();
        resolve_default_bindings(
            &mut bindings,
            &[SQL_INTEGER, SQL_WVARCHAR, SQL_GUID],
            OdbcVersion::Odbc3_80,
        );

        assert_eq!(bindings[0].target_type, SQL_C_SLONG);
        assert_eq!(bindings[1].target_type, SQL_C_WCHAR);
        assert_eq!(bindings[2].target_type, SQL_C_GUID);
        // The GUID deviation also narrows the rowset stride, because a
        // fixed-width target ignores the caller's 64-byte slot.
        assert_eq!(element_stride(bindings[2].target_type, 64), 16);
        assert_eq!(element_stride(bindings[1].target_type, 64), 64);
    }

    /// The declared ODBC version has to reach the resolver through the fetch,
    /// not just through a direct `resolve_default_bindings` call: `SQL_SS_TIME2`
    /// is the only mapping that moves with it, defaulting to `SQL_C_SS_TIME2` at
    /// 3.8 and `SQL_C_BINARY` below it.
    ///
    /// Both versions fail this row -- the mock only carries `int` payloads, which
    /// `column_value_to_bytes` refuses because an integer has no byte form fixed by
    /// the value alone -- so the resolved target is observed through *which*
    /// diagnostic comes back: `07006` for the typed 3.8 target that cannot take an
    /// int, `HYC00` for the binary 3.0 one. Hardcoding either version in
    /// `fetch_scroll_safe` flips one of these and fails the test.
    fn fetch_time_column_row_state(version: OdbcVersion) -> (SqlReturn, [u8; 5]) {
        fetch_time_column_row_state_with(version, |h| unsafe {
            sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0)
        })
    }

    /// Allocates the DBC under `version`, then fetches through `fetch`.
    fn fetch_time_column_row_state_with(
        version: OdbcVersion,
        fetch: impl FnOnce(&TestHandles) -> SqlReturn,
    ) -> (SqlReturn, [u8; 5]) {
        let h = TestHandles::with_env_dbc_stmt_version(version as u32);
        h.mark_dbc_connected();

        let mut metadata = int_columns(1);
        metadata[0].data_type = TdsDataType::TimeN;
        metadata[0].type_info.tds_type = TdsDataType::TimeN;

        let mut value = [0u8; 32];
        let mut indicator = [0 as SqlLen; 1];
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(metadata);
        }
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_DEFAULT,
                    value.as_mut_ptr().cast(),
                    value.len() as SqlLen,
                    indicator.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10]]);
        dbc.runtime
            .block_on(client.execute("SELECT time column".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        let rc = fetch(&h);
        (rc, last_state(&h))
    }

    #[test]
    fn a_default_binding_follows_the_declared_odbc_version() {
        // Asserting the return code alongside the SQLSTATE keeps this pinned to
        // the per-row outcome: an earlier, unrelated failure would report its
        // own diagnostic last and could otherwise masquerade as a match.
        assert_eq!(
            fetch_time_column_row_state(OdbcVersion::Odbc3_80),
            (SQL_ERROR, *b"07006"),
            "3.8 resolves SQL_SS_TIME2 to the typed SQL_C_SS_TIME2"
        );
        assert_eq!(
            fetch_time_column_row_state(OdbcVersion::Odbc3),
            (SQL_ERROR, *b"HYC00"),
            "3.0 resolves SQL_SS_TIME2 to SQL_C_BINARY, which is not delivered yet"
        );
    }

    /// msodbcsql copies the version onto the connection at `SQLAllocConnect`
    /// (`sqlcconn.cpp:618`) and `Sql2CDefault` reads only that copy, so a
    /// version declared after the DBC exists does not reach it. Only reachable
    /// without a Driver Manager, which refuses the call with `HY010`.
    #[test]
    fn a_version_declared_after_dbc_allocation_does_not_reach_the_dbc() {
        let state = fetch_time_column_row_state_with(OdbcVersion::Odbc3, |h| {
            h.declare_odbc_version(OdbcVersion::Odbc3_80 as u32);
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) }
        });
        assert_eq!(
            state,
            (SQL_ERROR, *b"HYC00"),
            "the DBC keeps the 3.0 it was allocated under"
        );
    }

    /// Every connection pooled under one ENV reads the version on each fetch,
    /// so the read must not wait on the ENV mutex that `SQLSetEnvAttr`,
    /// `SQLAllocHandle` and diagnostics share.
    #[test]
    fn a_default_binding_fetch_does_not_wait_on_the_env_lock() {
        let state = fetch_time_column_row_state_with(OdbcVersion::Odbc3, |h| {
            let stmt = h.stmt as usize;
            h.run_while_env_locked(move || unsafe {
                sql_fetch_scroll(stmt as SqlHandle, SQL_FETCH_NEXT, 0)
            })
            .expect("SQLFetchScroll blocked on the ENV mutex")
        });
        assert_eq!(state, (SQL_ERROR, *b"HYC00"));
    }

    /// A `SQL_C_DEFAULT` binding names no C type, so it carries no width
    /// contract: resolving a `uniqueidentifier` column to `SQL_C_GUID` must not
    /// write `sizeof(SQLGUID)` into a slot the application declared as 4 bytes.
    /// msodbcsql resolves the same column to `SQL_C_CHAR` and stays inside
    /// `BufferLength`, so writing past it would be both a divergence and an
    /// application-memory overrun.
    ///
    /// The backing array here is deliberately larger than the declared
    /// `BufferLength` so a regression is caught as bytes written past the
    /// declared width, not as a crash.
    #[test]
    fn a_default_binding_too_narrow_for_its_fixed_target_stays_unresolved() {
        let mut bindings = vec![binding(
            1,
            SQL_C_DEFAULT,
            ptr::null_mut(),
            4,
            ptr::null_mut(),
        )];
        resolve_default_bindings(&mut bindings, &guid_columns(1), OdbcVersion::Odbc3_80);
        assert_eq!(
            bindings[0].target_type, SQL_C_DEFAULT,
            "a 4-byte slot cannot hold the 16-byte SQL_C_GUID this would resolve to"
        );

        // BufferLength 0 is the documented idiom for a fixed-width target and
        // claims nothing about width, so it still resolves.
        let mut zero = vec![binding(
            1,
            SQL_C_DEFAULT,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
        )];
        resolve_default_bindings(&mut zero, &guid_columns(1), OdbcVersion::Odbc3_80);
        assert_eq!(zero[0].target_type, SQL_C_GUID);

        // A slot wide enough resolves normally.
        let mut wide = vec![binding(
            1,
            SQL_C_DEFAULT,
            ptr::null_mut(),
            16,
            ptr::null_mut(),
        )];
        resolve_default_bindings(&mut wide, &guid_columns(1), OdbcVersion::Odbc3_80);
        assert_eq!(wide[0].target_type, SQL_C_GUID);
    }

    /// A narrow `SQL_C_DEFAULT` slot on a vector column still resolves:
    /// msodbcsql delivers a NULL there and fails an undersized value in the
    /// vector conversion with `22027` (`VectorConverter.h:94-100`, `:119`),
    /// where an unresolved default would be refused with `07006`.
    #[test]
    fn a_narrow_default_vector_binding_resolves_and_checks_capacity_per_value() {
        use crate::api::odbc_types::{SQL_C_SS_VECTOR, SQL_SS_VECTOR};
        use crate::conversion::vector::VectorError;
        use mssql_tds::datatypes::sql_vector::SqlVector;
        for length in [4, 20] {
            let mut slot = [0xcc_u8; 32];
            let mut indicator: SqlLen = -7;
            let mut bindings = vec![binding(
                1,
                SQL_C_DEFAULT,
                slot.as_mut_ptr().cast(),
                length,
                &mut indicator,
            )];
            resolve_default_bindings(&mut bindings, &[SQL_SS_VECTOR], OdbcVersion::Odbc3_80);
            assert_eq!(bindings[0].target_type, SQL_C_SS_VECTOR, "length {length}");

            let text = TextOutput::UTF8;
            let outcome = unsafe { deliver_bound(&bindings[0], 0, 0, &ColumnValues::Null, text) };
            assert!(matches!(outcome, RowOutcome::Success), "length {length}");
            assert_eq!(indicator, SQL_NULL_DATA, "length {length}");

            indicator = -7;
            let value = ColumnValues::Vector(SqlVector::try_from_f32(vec![1.0, 2.0, 3.0]).unwrap());
            let outcome = unsafe { deliver_bound(&bindings[0], 0, 0, &value, text) };
            assert!(
                matches!(
                    outcome,
                    RowOutcome::Error(RowIssue::Vector(VectorError::BufferSize))
                ),
                "length {length}"
            );
            assert_eq!(indicator, -7, "length {length}: nothing is written");
            assert_eq!(slot, [0xcc; 32], "length {length}");
        }
    }

    /// The narrow-slot guard must actually stop the write: a regression that
    /// resolved anyway would put 16 bytes into the 4 the application declared.
    #[test]
    fn a_narrow_default_guid_binding_never_writes_past_the_declared_buffer() {
        const DECLARED: usize = 4;
        let mut backing = [0xEE_u8; 64];
        let mut indicator = [0 as SqlLen; 1];
        let mut bindings = vec![binding(
            1,
            SQL_C_DEFAULT,
            backing.as_mut_ptr().cast(),
            DECLARED as SqlLen,
            indicator.as_mut_ptr(),
        )];
        resolve_default_bindings(&mut bindings, &guid_columns(1), OdbcVersion::Odbc3_80);

        let value = ColumnValues::Uuid(uuid::Uuid::from_u128(
            0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10,
        ));
        let outcome = unsafe { deliver_bound(&bindings[0], 0, 0, &value, TextOutput::UTF8) };
        assert!(
            matches!(outcome, RowOutcome::Error(RowIssue::Unsupported)),
            "the row must fail rather than overrun the slot, got {outcome:?}"
        );
        assert!(
            backing[DECLARED..].iter().all(|&b| b == 0xEE),
            "nothing may be written past the declared BufferLength"
        );
    }

    /// A binding whose column is past the end of the result set keeps the
    /// placeholder. The fill loop skips it before delivery, matching msodbcsql,
    /// so the unresolved target is never reported.
    #[test]
    fn a_default_binding_without_metadata_stays_unresolved() {
        let mut bindings = vec![binding(
            9,
            SQL_C_DEFAULT,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
        )];
        resolve_default_bindings(&mut bindings, &[SQL_INTEGER], OdbcVersion::Odbc3_80);
        assert_eq!(bindings[0].target_type, SQL_C_DEFAULT);
    }

    fn assert_partial_buffered_row_delivery(buffered_prefix_columns: usize) {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut first = [0_i32; 2];
        let mut second = [0_i32; 2];
        let mut first_indicators = [0 as SqlLen; 2];
        let mut second_indicators = [0 as SqlLen; 2];
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(2));
        }
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    first.as_mut_ptr().cast(),
                    0,
                    first_indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    2,
                    SQL_C_SLONG,
                    second.as_mut_ptr().cast(),
                    0,
                    second_indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client =
            tds_client_from_partial_int_rows(vec![vec![10, 20]], buffered_prefix_columns);
        dbc.runtime
            .block_on(client.execute("SELECT partial buffered row".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(first[0], 10);
        assert_eq!(second[0], 20);
        assert_eq!(first_indicators[0], 4);
        assert_eq!(second_indicators[0], 4);
    }

    #[test]
    fn bound_row_writer_survives_continuation_after_row_header() {
        assert_partial_buffered_row_delivery(0);
    }

    #[test]
    fn bound_row_writer_survives_continuation_after_first_column() {
        assert_partial_buffered_row_delivery(1);
    }

    /// The cap is per result set, so advancing onto a new one must restart the
    /// budget; otherwise a spent cap would truncate every later result set.
    #[test]
    fn begin_result_set_restarts_the_max_rows_budget() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut stmt_state = stmt_handle.inner.lock().unwrap();

        stmt_state.max_rows = 3;
        stmt_state.rows_returned = 3;
        assert!(stmt_state.max_rows_reached());

        stmt_state.begin_result_set(int_columns(2));
        assert_eq!(stmt_state.rows_returned, 0);
        assert!(!stmt_state.max_rows_reached());
        // The cap itself is a statement attribute and survives the new result
        // set — only the count restarts.
        assert_eq!(stmt_state.max_rows, 3);
    }

    /// The cursor is forward-only, so every other orientation is rejected
    /// rather than silently treated as SQL_FETCH_NEXT.
    #[test]
    fn only_fetch_next_is_accepted() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        for orientation in [
            SQL_FETCH_FIRST,
            SQL_FETCH_LAST,
            SQL_FETCH_PRIOR,
            SQL_FETCH_ABSOLUTE,
            SQL_FETCH_RELATIVE,
        ] {
            let rc = unsafe { sql_fetch_scroll(h.stmt, orientation, 0) };
            assert_eq!(rc, SQL_ERROR, "orientation {orientation}");
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = stmt.inner.lock().unwrap();
            assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_HY106);
        }
    }

    /// The exhausted fast path fills the unused tail of the row status array,
    /// and its extent is the ARD header's `SQL_DESC_ARRAY_SIZE` (AB#48943) —
    /// the same storage `SQL_ATTR_ROW_ARRAY_SIZE` writes. Reading it needs the
    /// DESC lock, which is why this path drops the STMT lock before the walk;
    /// the walk must still happen, and must still cover the whole rowset.
    #[test]
    fn exhausted_cursor_fast_path_marks_the_status_array_from_the_ard() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        let mut rows_fetched: SqlULen = 99;
        let mut statuses = [0xBEEF_u16; 3];
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.result_set_exhausted = true;
            set_rows_fetched_ptr(&h, &mut rows_fetched);
            set_row_status_ptr(&h, statuses.as_mut_ptr());
        }
        // Sized through the descriptor spelling, never through StmtState.
        assert_eq!(
            unsafe {
                crate::api::set_desc_field::sql_set_desc_field_w(
                    h.ard(),
                    0,
                    SQL_DESC_ARRAY_SIZE as SqlSmallInt,
                    3 as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_NO_DATA
        );
        assert_eq!(rows_fetched, 0);
        assert_eq!(statuses, [SQL_ROW_NOROW; 3]);
    }

    /// The exhausted fast path snapshots `row_status_ptr` under the STMT lock
    /// but reads the extent under the DESC lock after releasing it. Claiming
    /// `STMT_STATE_FETCH_IN_PROGRESS` before dropping the STMT lock is what
    /// keeps the pair consistent; this pins that the setter is actually
    /// refused.
    ///
    /// The helper thread holds the ARD lock for the whole check, parking the
    /// fetch inside the window rather than racing it. It takes the
    /// DESC-then-STMT order the crate forbids in driver code, which is safe
    /// only because the fetch releases the STMT lock before reaching for the
    /// DESC one — there is no hold-and-wait cycle to close.
    #[test]
    fn exhausted_fast_path_refuses_a_concurrent_rowset_resize() {
        use std::sync::mpsc;

        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        // One element bound, and one is the extent the fetch must keep using.
        let mut statuses = [0xBEEF_u16; 1];
        set_row_array_size(&h, 1);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.result_set_exhausted = true;
            set_row_status_ptr(&h, statuses.as_mut_ptr());
        }

        // Raw handles are not `Send`; move them as addresses instead.
        let stmt_addr = h.stmt as usize;
        let ard_addr = h.ard() as usize;
        let (holding_tx, holding_rx) = mpsc::channel::<()>();
        let (rc_tx, rc_rx) = mpsc::channel::<SqlReturn>();

        let helper = std::thread::spawn(move || {
            let ard = unsafe { handle_from_raw::<DescHandle>(ard_addr as SqlHandle) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_addr as SqlHandle) };
            let guard = ard.inner.lock().unwrap();
            holding_tx.send(()).unwrap();

            // The fetch cannot leave the window while this thread holds the
            // ARD lock, so polling for the claim terminates rather than racing.
            let mut claimed = false;
            for _ in 0..100_000 {
                if stmt
                    .inner
                    .lock()
                    .map(|s| s.has_state(STMT_STATE_FETCH_IN_PROGRESS))
                    .unwrap_or(false)
                {
                    claimed = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(claimed, "the fast path must claim the statement");

            let rc = unsafe {
                crate::api::set_stmt_attr::sql_set_stmt_attr_w(
                    stmt_addr as SqlHandle,
                    SQL_ATTR_ROW_ARRAY_SIZE,
                    4 as SqlPointer,
                    0,
                )
            };
            rc_tx.send(rc).unwrap();
            drop(guard);
        });

        holding_rx.recv().unwrap();
        let fetch_rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        helper.join().unwrap();

        assert_eq!(
            rc_rx.recv().unwrap(),
            SQL_ERROR,
            "resizing the rowset mid-fetch must be refused, not silently applied"
        );
        assert_eq!(fetch_rc, SQL_NO_DATA);
        assert_eq!(
            statuses, [SQL_ROW_NOROW; 1],
            "the one bound element is written, and only that one"
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(
            !stmt
                .inner
                .lock()
                .unwrap()
                .has_state(STMT_STATE_FETCH_IN_PROGRESS),
            "the claim must be released before returning"
        );
    }

    /// Releasing the claim needs the STMT lock back, and that lock can be
    /// poisoned while the fetch waits on the ARD. Absorbing it would leave the
    /// claim set *and* report `SQL_NO_DATA`, which the crate's poisoned-mutex
    /// contract forbids. The ARD itself is readable here, so only the relock
    /// can produce the error.
    #[test]
    fn exhausted_fast_path_errors_when_the_claim_cannot_be_released() {
        use std::sync::mpsc;

        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        let mut statuses = [0xBEEF_u16; 2];
        set_row_array_size(&h, 2);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.result_set_exhausted = true;
            set_row_status_ptr(&h, statuses.as_mut_ptr());
        }

        let stmt_addr = h.stmt as usize;
        let ard_addr = h.ard() as usize;
        let (holding_tx, holding_rx) = mpsc::channel::<()>();

        let helper = std::thread::spawn(move || {
            let ard = unsafe { handle_from_raw::<DescHandle>(ard_addr as SqlHandle) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_addr as SqlHandle) };
            let guard = ard.inner.lock().unwrap();
            holding_tx.send(()).unwrap();

            // Holding the ARD lock parks the fetch between dropping the STMT
            // lock and reacquiring it, which is the only window in which this
            // poisoning is reachable.
            let mut claimed = false;
            for _ in 0..100_000 {
                if stmt
                    .inner
                    .lock()
                    .map(|s| s.has_state(STMT_STATE_FETCH_IN_PROGRESS))
                    .unwrap_or(false)
                {
                    claimed = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(claimed, "the fast path must claim the statement");
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _g = stmt.inner.lock().unwrap();
                panic!("poison the stmt lock");
            }));
            drop(guard);
        });

        holding_rx.recv().unwrap();
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        helper.join().unwrap();

        assert_eq!(
            rc, SQL_ERROR,
            "a poisoned relock must not be reported as SQL_NO_DATA"
        );
        // Let the fixture tear down through the normal free path.
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.clear_poison();
    }

    /// The claim above is only safe if every exit releases it — a statement
    /// left marked fetch-in-progress refuses its own rowset setters forever.
    /// Covers all three arms, including the poisoned one that returns early.
    #[test]
    fn exhausted_fast_path_always_releases_its_claim() {
        for arm in ["size", "gone", "poisoned"] {
            let mut h = TestHandles::with_env_dbc_stmt();
            let explicit = h.alloc_explicit_desc();
            open_cursor(&h);
            let mut statuses = [0xBEEF_u16; 2];
            {
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                let mut s = stmt.inner.lock().unwrap();
                s.result_set_exhausted = true;
                set_row_status_ptr(&h, statuses.as_mut_ptr());
            }
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            match arm {
                "gone" => {
                    assert_eq!(h.free_explicit_desc(explicit), SQL_SUCCESS);
                    stmt.inner.lock().unwrap().active_ard = Some(explicit);
                }
                "poisoned" => {
                    let ard = unsafe { handle_from_raw::<DescHandle>(h.ard()) };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _g = ard.inner.lock().unwrap();
                        panic!("poison the ard lock");
                    }));
                }
                _ => {}
            }

            let _ = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
            assert!(
                !stmt
                    .inner
                    .lock()
                    .unwrap()
                    .has_state(STMT_STATE_FETCH_IN_PROGRESS),
                "{arm}: the claim must be released on every exit"
            );
            if arm == "gone" {
                stmt.inner.lock().unwrap().active_ard = None;
            }
        }
    }

    #[test]
    fn exhausted_cursor_fast_path_uses_implicit_ard_after_explicit_free() {
        let mut h = TestHandles::with_env_dbc_stmt();
        let explicit = h.alloc_explicit_desc();
        open_cursor(&h);
        let mut rows_fetched: SqlULen = 99;
        let mut statuses = [0xBEEF_u16; 2];
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut s = stmt.inner.lock().unwrap();
            s.result_set_exhausted = true;
            set_rows_fetched_ptr(&h, &mut rows_fetched);
            set_row_status_ptr(&h, statuses.as_mut_ptr());
        }
        stmt.inner.lock().unwrap().active_ard = Some(explicit);
        assert_eq!(h.free_explicit_desc(explicit), SQL_SUCCESS);

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_NO_DATA,
            "a concurrently freed ARD must not turn a known SQL_NO_DATA into an error"
        );
        assert_eq!(rows_fetched, 0, "the fetched count is still reported");
        assert_eq!(
            statuses,
            [SQL_ROW_NOROW, 0xBEEF],
            "the implicit ARD's extent applies after the association is reset"
        );
    }

    /// A poisoned ARD must not be absorbed into normal completion: reporting
    /// `SQL_NO_DATA` through an internal synchronization failure would violate
    /// the crate's poisoned-mutex contract, so this fails with `SQL_ERROR`
    /// even though the descriptor is only consulted to size an optional walk.
    #[test]
    fn exhausted_cursor_fast_path_errors_on_a_poisoned_ard() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        let mut statuses = [0xBEEF_u16; 2];
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.result_set_exhausted = true;
            set_row_status_ptr(&h, statuses.as_mut_ptr());
        }
        let ard = unsafe { handle_from_raw::<DescHandle>(h.ard()) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ard.inner.lock().unwrap();
            panic!("poison the ard lock");
        }));

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_ERROR
        );
        assert_eq!(last_state(&h), SQLSTATE_HY000);
        assert_eq!(
            statuses, [0xBEEF_u16; 2],
            "an unreadable ARD must not be walked with a guessed extent"
        );
    }

    /// The poisoned ARD has been read either way, so it is reported even when
    /// no status array would have been walked.
    #[test]
    fn exhausted_cursor_fast_path_errors_on_a_poisoned_ard_without_a_status_array() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().result_set_exhausted = true;
        }
        let ard = unsafe { handle_from_raw::<DescHandle>(h.ard()) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ard.inner.lock().unwrap();
            panic!("poison the ard lock");
        }));

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_ERROR
        );
        assert_eq!(last_state(&h), SQLSTATE_HY000);
    }

    /// A poisoned IRD fails the fetch with `HY000` and releases the claim.
    #[test]
    fn fetch_errors_on_a_poisoned_ird_and_releases_its_claim() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        let ird = unsafe { handle_from_raw::<DescHandle>(h.ird()) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ird.inner.lock().unwrap();
            panic!("poison the ird lock");
        }));

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_ERROR
        );
        assert_eq!(last_state(&h), SQLSTATE_HY000);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(
            !stmt
                .inner
                .lock()
                .unwrap()
                .has_state(STMT_STATE_FETCH_IN_PROGRESS)
        );
    }

    /// `SQL_DESC_ARRAY_SIZE` on the ARD is the same setting as
    /// `SQL_ATTR_ROW_ARRAY_SIZE`, so writing it through the descriptor
    /// spelling must size the rowset a block fetch actually delivers — not
    /// merely round-trip through `SQLGetDescField`. The pre-fix driver
    /// returned a single row here while reporting success.
    #[test]
    fn descriptor_array_size_drives_the_block_fetch_rowset() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut values = [0_i32; 3];
        let mut indicators = [0 as SqlLen; 3];
        let mut rows_fetched: SqlULen = 0;
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(1));
            set_rows_fetched_ptr(&h, &mut rows_fetched);
        }
        assert_eq!(
            unsafe {
                crate::api::set_desc_field::sql_set_desc_field_w(
                    h.ard(),
                    0,
                    SQL_DESC_ARRAY_SIZE as SqlSmallInt,
                    3 as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );

        // The statement attribute reports the descriptor's value, so the two
        // getters cannot disagree about one logical setting.
        let mut reported: SqlULen = 0;
        assert_eq!(
            unsafe {
                crate::api::set_stmt_attr::sql_get_stmt_attr_w(
                    h.stmt,
                    SQL_ATTR_ROW_ARRAY_SIZE,
                    (&mut reported as *mut SqlULen).cast(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(reported, 3);

        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    values.as_mut_ptr().cast(),
                    0,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10], vec![20], vec![30]]);
        dbc.runtime
            .block_on(client.execute("SELECT descriptor rowset".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(rows_fetched, 3, "the descriptor sized the rowset");
        assert_eq!(values, [10, 20, 30]);
    }

    /// Rowset controls set only through their ARD/IRD descriptor fields must
    /// drive the fetch, not merely round-trip.
    #[test]
    fn descriptor_spellings_drive_the_block_fetch() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        // The offset skips two `i32` values and one `SQLLEN` indicator.
        let mut values = [-1_i32; 5];
        let mut indicators = [-7 as SqlLen; 4];
        let mut rows_fetched: SqlULen = 0;
        let mut statuses = [0xBEEF_u16; 3];
        let mut offset: SqlULen = size_of::<SqlLen>() as SqlULen;
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(1));
        }
        let set_field = |desc: SqlHandle, field: SqlUSmallInt, value: SqlPointer| {
            assert_eq!(
                unsafe {
                    crate::api::set_desc_field::sql_set_desc_field_w(
                        desc,
                        0,
                        field as SqlSmallInt,
                        value,
                        0,
                    )
                },
                SQL_SUCCESS,
                "set descriptor field {field}"
            );
        };
        set_field(h.ard(), SQL_DESC_ARRAY_SIZE, 3 as SqlPointer);
        set_field(h.ard(), SQL_DESC_BIND_OFFSET_PTR, (&raw mut offset).cast());
        set_field(
            h.ird(),
            SQL_DESC_ROWS_PROCESSED_PTR,
            (&raw mut rows_fetched).cast(),
        );
        set_field(
            h.ird(),
            SQL_DESC_ARRAY_STATUS_PTR,
            statuses.as_mut_ptr().cast(),
        );
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    values.as_mut_ptr().cast(),
                    0,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10], vec![20], vec![30]]);
        dbc.runtime
            .block_on(client.execute("SELECT descriptor spellings".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS
        );
        assert_eq!(
            rows_fetched, 3,
            "IRD SQL_DESC_ROWS_PROCESSED_PTR received the count"
        );
        assert_eq!(
            statuses, [SQL_ROW_SUCCESS; 3],
            "IRD SQL_DESC_ARRAY_STATUS_PTR received the statuses"
        );
        assert_eq!(
            values,
            [-1, -1, 10, 20, 30],
            "ARD SQL_DESC_BIND_OFFSET_PTR displaced every row"
        );
        assert_eq!(indicators[0], -7, "the indicator slack is untouched");
    }

    #[test]
    fn fetch_without_an_open_cursor_is_a_cursor_state_error() {
        let h = TestHandles::with_env_dbc_stmt();
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        assert_eq!(
            s.diag_records.last().unwrap().sql_state,
            ERR_INVALID_CURSOR_STATE.state
        );
    }

    /// A cursor already known exhausted (set by a prior fetch's peek past its
    /// last row) reports SQL_NO_DATA without ever touching the connection —
    /// not even to discover it has no client at all. This is what lets the
    /// answer stay correct regardless of what else is happening on the DBC.
    #[test]
    fn exhausted_cursor_fast_path_never_touches_the_connection() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.result_set_exhausted = true;
        }
        // DBC is left disconnected with no client at all: if the fast path
        // reached for the connection this would fail with a different
        // SQLSTATE (not connected / no active client) instead of SQL_NO_DATA.
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_NO_DATA);
    }

    /// A prior fetch's read-ahead peek can have discovered a trailing SQL
    /// Server error instead of a clean end of set (see AB#47508's
    /// `release_busy_if_row_exhausted`), deferred via `pending_fetch_error`
    /// since that fetch call had already committed to delivering its own
    /// row successfully. The next `SQLFetch`/`SQLFetchScroll` — the call
    /// that would have hit this error directly without the peek's
    /// read-ahead — must drain and report it instead of silently reporting
    /// `SQL_NO_DATA`, and must not need the connection to do so.
    #[test]
    fn exhausted_cursor_fast_path_surfaces_a_pending_fetch_error() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.result_set_exhausted = true;
            s.batch_exhausted = true;
            s.pending_fetch_error = Some(TdsError::ProtocolError(
                "simulated trailing SQL Server error".to_string(),
            ));
        }
        // Same as the sibling test: no connection is configured at all, so a
        // fallthrough to the normal fetch path would fail differently.
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_ERROR);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        assert!(
            s.diag_records
                .iter()
                .any(|d| d.message.contains("simulated trailing SQL Server error")),
            "the deferred error must be posted, not silently dropped as SQL_NO_DATA"
        );
        assert!(
            s.pending_fetch_error.is_none(),
            "must be taken so it cannot leak into a later call"
        );
        assert!(
            !s.has_state(STMT_STATE_CURSOR_OPEN),
            "matches the ordinary fetch-error tail: the cursor cannot be resumed after this"
        );
    }

    /// Given the *consequence* of AB#47508's fix (a cursor whose fetch has
    /// already released the busy claim and marked its result set
    /// exhausted — the two post-conditions `release_busy_if_row_exhausted`
    /// produces, taken as a precondition here since driving a real
    /// one-row `fill_rowset` fetch through this crate's downstream
    /// scripted-token test harness cannot itself produce a positioned row,
    /// see `real_zero_row_fetch_through_fill_rowset_releases_active_stmt`
    /// below for the closest achievable real-fetch equivalent): statement B
    /// must then be able to claim the connection without seeing "Connection
    /// is busy with results for another command", and A must still be able
    /// to report SQL_NO_DATA afterward — including while B is actively
    /// using the connection.
    #[test]
    fn one_statements_exhausted_cursor_does_not_block_another_statements_execute() {
        let mut h = TestHandles::with_env_dbc_stmt();
        let stmt_b = h.alloc_extra_stmt();
        h.mark_dbc_connected();

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(tds_client_from_tokens(vec![]));
            // active_stmt is None: statement A's fetch already released it.
        }
        {
            let stmt_a = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut sa = stmt_a.inner.lock().unwrap();
            sa.set_state(STMT_STATE_CURSOR_OPEN);
            sa.result_set_exhausted = true;
        }

        let stmt_b_handle = unsafe { handle_from_raw::<StmtHandle>(stmt_b) };
        let claimed = crate::api::exec_common::claim_connection(dbc, stmt_b_handle, stmt_b, "test");
        assert!(
            claimed.is_ok(),
            "statement B must claim the connection instead of seeing HY000 busy"
        );

        // Put B's claim in place, as the real execute path would, then confirm
        // A can still report SQL_NO_DATA without contending for the connection.
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .set_owner_for_test(Some(stmt_b));
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(
            rc, SQL_NO_DATA,
            "A's exhausted cursor must not contend with B's active claim"
        );
    }

    /// The real-fetch counterpart to the test above: drives an actual
    /// zero-row result set (`SELECT ... WHERE 1=0`) through `sql_fetch_scroll`
    /// → `fill_rowset` → the real `peek_is_safe` branch →
    /// `release_busy_if_row_exhausted`, and observes `active_stmt` become
    /// `None` as a *produced effect* of that real code path rather than a
    /// hand-set precondition. Fails on `main`, which has no early-release
    /// logic at all.
    ///
    /// This is the closest equivalent this crate's test harness can drive:
    /// [`mssql_tds::test_client_support`]'s scripted-token replay has no real
    /// row bytes (see its module doc), so `next_row_cursor` can only ever
    /// return `Ok(false)`/`Err` for it, never `Ok(true)` positioned on an
    /// actual row — a genuine *one*-row variant of this test is not
    /// reachable from mssql-odbc today without extending that harness (in
    /// `mssql-tds`) with a "positioned row" scripted-token variant.
    #[test]
    fn real_zero_row_fetch_through_fill_rowset_releases_active_stmt() {
        let h = TestHandles::with_env_dbc_stmt();
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(1);
        }
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_tokens(vec![col_metadata_empty(), done_no_more()]);
        dbc.runtime
            .block_on(client.execute("SELECT 1 WHERE 1=0;".to_string(), ()))
            .unwrap();
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }

        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };

        assert_eq!(rc, SQL_NO_DATA);
        assert!(
            dbc.inner.lock().unwrap().wire.statement_owner().is_none(),
            "a real fetch through fill_rowset that finds the result set \
             already exhausted must release active_stmt itself (AB#47508) — \
             this never happens on main"
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stmt.inner.lock().unwrap().result_set_exhausted);
    }

    #[test]
    fn unbound_fetch_reports_output_conversion_failure_after_rowset() {
        for row_count in 0..=2 {
            for poison_ipd in [false, true] {
                for stale_binding in [false, true] {
                    for returned in [true, false] {
                        assert_unbound_fetch_output_failure(
                            row_count,
                            poison_ipd,
                            stale_binding,
                            returned,
                        );
                    }
                }
            }
        }
    }

    /// `stale_binding` binds column 2 of this one-column result, as left over
    /// from a wider one: the fill loop skips it, so the rowset is still unbound.
    /// Without a `returned` value the batch has nothing to write, so even an
    /// unreadable IPD leaves the fetch clean.
    fn assert_unbound_fetch_output_failure(
        row_count: usize,
        poison_ipd: bool,
        stale_binding: bool,
        returned: bool,
    ) {
        use crate::api::bind_param::sql_bind_parameter;
        use crate::api::odbc_types::{SQL_PARAM_OUTPUT, SQL_VARCHAR};
        use mssql_tds::datatypes::column_values::ColumnValues;
        use mssql_tds::query::result::ReturnValue;
        use mssql_tds::test_client_support::{
            done_in_proc_more, done_proc_no_more, return_value,
            tds_client_from_int_rows_with_trailing_tokens,
        };
        use mssql_tds::token::tokenitems::ReturnValueStatus;

        let h = TestHandles::with_env_dbc_stmt();
        let has_rows = row_count != 0;
        if has_rows {
            set_row_array_size(&h, 2);
        }
        let mut stale = [-7_i32; 2];
        let mut stale_lengths: [SqlLen; 2] = [-7; 2];
        if stale_binding {
            bind_ok(
                h.stmt,
                2,
                SQL_C_SLONG,
                stale.as_mut_ptr().cast(),
                4,
                &mut stale_lengths[0],
            );
        }
        let mut value = -1_i32;
        let mut indicator = -1;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_OUTPUT,
                    SQL_C_SLONG,
                    SQL_VARCHAR,
                    8,
                    0,
                    std::ptr::from_mut(&mut value).cast(),
                    4,
                    &raw mut indicator,
                )
            },
            SQL_SUCCESS
        );
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.column_metadata = int_columns(1);
        }
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut tail = vec![
            done_in_proc_more(),
            return_value(ReturnValue {
                param_ordinal: 0,
                param_name: "@P1".to_owned(),
                value: ColumnValues::String(SqlString::new(
                    b"invalid".to_vec(),
                    EncodingType::Utf8,
                )),
                column_metadata: Box::new(int_columns(1).remove(0)),
                status: ReturnValueStatus::OutputParam,
            }),
            done_proc_no_more(),
        ];
        if !returned {
            tail.remove(1);
        }
        let mut client = if has_rows {
            tds_client_from_int_rows_with_trailing_tokens(vec![vec![1]; row_count], tail)
        } else {
            tds_client_from_tokens(std::iter::once(col_metadata_empty()).chain(tail).collect())
        };
        dbc.runtime
            .block_on(client.execute("SELECT 1 WHERE 1=0;".to_string(), ()))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        if row_count == 2 {
            assert_eq!(
                unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
                SQL_SUCCESS
            );
            assert_eq!((value, indicator), (-1, -1));
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.rows_returned, 2);
            assert!(state.result_set_exhausted);
            assert_eq!(state.pending_output_params.is_some(), returned);
            assert!(state.diag_records.is_empty());
        }
        let ipd = unsafe { handle_from_raw::<crate::handles::desc::DescHandle>(stmt.ipd) };
        if poison_ipd {
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _guard = ipd.inner.lock().unwrap();
                    panic!("poison the IPD lock");
                }))
                .is_err()
            );
        }
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        if poison_ipd {
            ipd.inner.clear_poison();
        }
        if !returned {
            assert_eq!(
                rc,
                if row_count == 1 {
                    SQL_SUCCESS
                } else {
                    SQL_NO_DATA
                }
            );
            assert_eq!((value, indicator), (-1, -1));
            let state = stmt.inner.lock().unwrap();
            assert!(state.diag_records.is_empty());
            assert!(state.pending_output_params.is_none());
            return;
        }
        assert_eq!(
            rc,
            if row_count == 1 && !poison_ipd {
                SQL_SUCCESS_WITH_INFO
            } else {
                SQL_ERROR
            },
            "row_count={row_count}, poison_ipd={poison_ipd}"
        );
        assert_eq!((value, indicator), (-1, if poison_ipd { -1 } else { 0 }));
        assert_eq!((stale, stale_lengths), ([-7; 2], [-7; 2]));
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(
            state.diag_records[0].sql_state,
            if poison_ipd { *b"HY000" } else { *b"22018" }
        );
        assert!(state.pending_output_params.is_none());
    }

    #[test]
    fn zero_row_fetch_surfaces_terminal_info_once_on_no_data() {
        use mssql_tds::test_client_support::info;

        let h = TestHandles::with_env_dbc_stmt();
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(1);
        }
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_tokens(vec![
            col_metadata_empty(),
            info(8153, 10, "Null value is eliminated by an aggregate."),
            done_no_more(),
        ]);
        dbc.runtime
            .block_on(client.execute("SELECT 1 WHERE 1=0;".to_string(), ()))
            .unwrap();
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_NO_DATA
        );
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = stmt.inner.lock().unwrap();
            assert_eq!(s.diag_records.len(), 1);
            assert_eq!(s.diag_records[0].sql_state, *b"01003");
            assert_eq!(s.diag_records[0].native_error, 8153);
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_NO_DATA
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
    }

    #[test]
    fn row_fetch_with_terminal_info_returns_success_with_info() {
        use mssql_tds::test_client_support::info;

        let h = TestHandles::with_env_dbc_stmt();
        let mut value = [0_i32];
        let mut indicator = [0 as SqlLen];
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(1);
        }
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    value.as_mut_ptr().cast(),
                    0,
                    indicator.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows_with_trailing_tokens(
            vec![vec![7]],
            vec![
                info(8153, 10, "Null value is eliminated by an aggregate."),
                done_select_no_more(),
            ],
        );
        dbc.runtime
            .block_on(client.execute("SELECT 7;".to_string(), ()))
            .unwrap();
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(value[0], 7);
        assert_eq!(indicator[0], 4);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        assert_eq!(s.diag_records.len(), 1);
        assert_eq!(s.diag_records[0].sql_state, *b"01003");
        assert_eq!(s.diag_records[0].native_error, 8153);
    }

    /// A row-conversion diagnostic describes a row that left the wire before
    /// the terminal read-ahead ran, so it must be reported ahead of the
    /// terminal INFO rather than appended after it — `SQLGetDiagRec` is
    /// ordinal, and msodbcsql inserts each record as its token is parsed.
    #[test]
    fn row_conversion_diagnostic_precedes_terminal_info() {
        use mssql_tds::test_client_support::info;

        let h = TestHandles::with_env_dbc_stmt();
        let mut text = [0_u8; 4];
        let mut indicator = [0 as SqlLen];
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(1);
        }
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    text.as_mut_ptr().cast(),
                    text.len() as SqlLen,
                    indicator.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // 1234567 cannot fit a 4-byte character target, so the row reports
        // 22003 while a terminal INFO still waits unread on the wire.
        let mut client = tds_client_from_int_rows_with_trailing_tokens(
            vec![vec![1234567]],
            vec![
                info(8153, 10, "Null value is eliminated by an aggregate."),
                done_select_no_more(),
            ],
        );
        dbc.runtime
            .block_on(client.execute("SELECT 1234567;".to_string(), ()))
            .unwrap();
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_ERROR
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        let states: Vec<[u8; 5]> = s.diag_records.iter().map(|d| d.sql_state).collect();
        assert_eq!(
            states,
            [*b"22003", *b"01003"],
            "the failed row was read before the terminal INFO token, so it \
             must be reported first"
        );
    }

    /// The same promotion must hold when the batch has a further result set
    /// pending: the INFO arrived before this result set's DONE, so the fetch
    /// that consumed it owns it, even though the connection stays claimed and
    /// `SQLMoreResults` has not run yet.
    #[test]
    fn row_fetch_with_terminal_info_before_a_second_result_returns_success_with_info() {
        use mssql_tds::test_client_support::{done_more, info};

        let h = TestHandles::with_env_dbc_stmt();
        let mut value = [0_i32];
        let mut indicator = [0 as SqlLen];
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(1);
        }
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    value.as_mut_ptr().cast(),
                    0,
                    indicator.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows_with_trailing_tokens(
            vec![vec![7]],
            vec![
                info(8153, 10, "Null value is eliminated by an aggregate."),
                done_more(),
                col_metadata_empty(),
                done_select_no_more(),
            ],
        );
        dbc.runtime
            .block_on(client.execute("SELECT 7; SELECT 1;".to_string(), ()))
            .unwrap();
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_SUCCESS_WITH_INFO,
            "the warning belongs to this fetch, not to a later SQLMoreResults"
        );
        assert_eq!(value[0], 7);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        assert_eq!(s.diag_records.len(), 1);
        assert_eq!(s.diag_records[0].sql_state, *b"01003");
        assert_eq!(s.diag_records[0].native_error, 8153);
    }

    /// Positions on a plain batch executed as `SQLExecDirect` runs it: the first
    /// statement returns the row (1, 1) and then fails with 8134; with `more`,
    /// `SELECT 42` follows.
    fn position_on_failing_rowset(h: &TestHandles, more: bool) {
        use mssql_tds::test_client_support::{col_metadata, done_more};

        let ending = if more {
            vec![done_more(), col_metadata(int_columns(1)), done_no_more()]
        } else {
            vec![done_no_more()]
        };
        position_on_failing_statement(h, ending);
    }

    /// The same statement run by `EXEC sp_executesql`, ended as SQL Server ends
    /// it there: DONEINPROC, RETURNSTATUS, then DONEPROC. With `more`,
    /// `SELECT 42` follows the procedure.
    fn position_on_failing_procedure_rowset(h: &TestHandles, more: bool) {
        use mssql_tds::test_client_support::{
            col_metadata, done_in_proc_more_error, done_proc_more, done_proc_no_more, return_status,
        };

        let mut ending = vec![done_in_proc_more_error(), return_status(8134)];
        if more {
            ending.extend([
                done_proc_more(),
                col_metadata(int_columns(1)),
                done_no_more(),
            ]);
        } else {
            ending.push(done_proc_no_more());
        }
        position_on_failing_statement(h, ending);
    }

    /// Positions on a statement returning the row (1, 1) and failing with 8134,
    /// followed by `ending`, executed as `SQLExecDirect` runs a plain batch. A
    /// later row set returns 42.
    fn position_on_failing_statement(
        h: &TestHandles,
        ending: Vec<mssql_tds::test_client_support::ScriptedToken>,
    ) {
        position_on_failing_statement_pausing(h, ending, None);
    }

    /// [`position_on_failing_statement`], with the response pausing before
    /// `ending[pause]` when given.
    fn position_on_failing_statement_pausing(
        h: &TestHandles,
        ending: Vec<mssql_tds::test_client_support::ScriptedToken>,
        pause: Option<usize>,
    ) {
        use mssql_tds::connection::tds_client::{BatchErrorMode, ExecuteOptions};
        use mssql_tds::test_client_support::{
            col_metadata, sql_error, tds_client_from_tokens_with_int_rowsets,
            tds_client_pausing_before,
        };

        let mut tokens = vec![
            col_metadata(int_columns(2)),
            sql_error(8134, 16, "Divide by zero error encountered."),
        ];
        let lead = tokens.len();
        tokens.extend(ending);
        let rowsets = vec![vec![vec![1, 1]], vec![vec![42]]];
        let mut client = match pause {
            Some(index) => tds_client_pausing_before(tokens, rowsets, lead + index),
            None => tds_client_from_tokens_with_int_rowsets(tokens, rowsets),
        };
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.runtime
            .block_on(client.execute(
                "SELECT n, 1/(2-n) FROM t; SELECT 42;".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            ))
            .unwrap();
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(2);
        }
        let mut ds = dbc.inner.lock().unwrap();
        ds.wire.put_client_for_test(client);
        ds.wire.set_owner_for_test(Some(h.stmt));
    }

    fn bind_int_column(
        h: &TestHandles,
        column: SqlUSmallInt,
        values: &mut [i32],
        ind: &mut [SqlLen],
    ) {
        assert_eq!(
            unsafe {
                sql_bind_col(
                    h.stmt,
                    column,
                    SQL_C_SLONG,
                    values.as_mut_ptr().cast(),
                    0,
                    ind.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
    }

    fn fetch_next(h: &TestHandles) -> SqlReturn {
        unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) }
    }

    fn wire_owner(h: &TestHandles) -> Option<SqlHandle> {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().wire.statement_owner()
    }

    fn posted_native(h: &TestHandles, native: i32) -> bool {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        s.diag_records.iter().any(|d| d.native_error == native)
    }

    /// msodbcsql leaves the ERROR after a delivered row for the next fetch,
    /// answers the fetch after it with SQL_NO_DATA, and SQLMoreResults reaches
    /// the next statement (measured on 18.7.1.1). The read-ahead past the row
    /// finds the error first, so it must keep both the error and the batch.
    #[test]
    fn bound_fetch_reports_a_continued_statement_error_on_the_next_fetch() {
        use crate::api::more_results::sql_more_results;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_rowset(&h, true);
        let (mut first, mut second) = ([0_i32], [0_i32]);
        let (mut first_ind, mut second_ind) = ([0 as SqlLen], [0 as SqlLen]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);
        bind_int_column(&h, 2, &mut second, &mut second_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!((first[0], second[0]), (1, 1));
        assert!(!posted_native(&h, 8134));
        assert_eq!(wire_owner(&h), Some(h.stmt));
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
        assert_eq!(wire_owner(&h), Some(h.stmt));

        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(first[0], 42);
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
        assert_eq!(wire_owner(&h), None);
    }

    /// msodbcsql returns the rows a block fetch read before an ERROR token with
    /// SQL_SUCCESS and reports the error on the next fetch, which fetches no
    /// rows; SQLMoreResults then reaches the next statement (measured on
    /// 18.7.1.1). Releasing the connection here would strand the rest of the
    /// batch on the wire for the next command to trip over.
    #[test]
    fn block_fetch_returns_rows_before_a_continued_statement_error() {
        use crate::api::more_results::sql_more_results;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_rowset(&h, true);
        set_row_array_size(&h, 10);
        let mut fetched: SqlULen = 99;
        let mut statuses = [0 as SqlUSmallInt; 10];
        set_rows_fetched_ptr(&h, &mut fetched);
        set_row_status_ptr(&h, statuses.as_mut_ptr());
        let (mut first, mut second) = ([0_i32; 10], [0_i32; 10]);
        let (mut first_ind, mut second_ind) = ([0 as SqlLen; 10], [0 as SqlLen; 10]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);
        bind_int_column(&h, 2, &mut second, &mut second_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!((fetched, first[0], second[0]), (1, 1, 1));
        assert_eq!(statuses[..2], [SQL_ROW_SUCCESS, SQL_ROW_NOROW]);
        assert!(!posted_native(&h, 8134));
        assert_eq!(wire_owner(&h), Some(h.stmt));
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert_eq!(fetched, 0);
        assert!(posted_native(&h, 8134));
        assert_eq!(fetch_next(&h), SQL_NO_DATA);

        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!((fetched, first[0]), (1, 42));
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
        assert_eq!(wire_owner(&h), None);
    }

    /// The same deferral when the failed statement ends the batch (msodbcsql
    /// 18.7.1.1): the rows come back with SQL_SUCCESS, the connection is free,
    /// and the next fetch reports the error.
    #[test]
    fn block_fetch_defers_an_error_that_ends_the_batch() {
        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_rowset(&h, false);
        set_row_array_size(&h, 10);
        let mut fetched: SqlULen = 99;
        set_rows_fetched_ptr(&h, &mut fetched);
        let (mut first, mut second) = ([0_i32; 10], [0_i32; 10]);
        let (mut first_ind, mut second_ind) = ([0 as SqlLen; 10], [0 as SqlLen; 10]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);
        bind_int_column(&h, 2, &mut second, &mut second_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!((fetched, first[0]), (1, 1));
        assert_eq!(wire_owner(&h), None);
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert_eq!(fetched, 0);
        assert!(posted_native(&h, 8134));
        assert_eq!(fetch_next(&h), SQL_NO_DATA, "the cursor stays open");
    }

    /// A fetch that reads the failed statement's error itself, with no rows to
    /// return, reports it and keeps the batch: the row before it was not fully
    /// read, so no read-ahead ran (msodbcsql 18.7.1.1 answers the next fetch
    /// with SQL_NO_DATA and SQLMoreResults continues).
    #[test]
    fn fetch_that_reads_a_continued_statement_error_keeps_the_batch() {
        use crate::api::more_results::sql_more_results;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_rowset(&h, true);
        let (mut first, mut first_ind) = ([0_i32], [0 as SqlLen]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(wire_owner(&h), Some(h.stmt));
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(first[0], 42);
    }

    /// SQLMoreResults that meets a deferred continued error reports it as the
    /// failed statement's result and continues on the next call. msodbcsql
    /// returns SQL_NO_DATA here and leaves the rest of the batch unread, so the
    /// connection stays busy (docs/parity-deviations.md).
    #[test]
    fn more_results_reports_a_deferred_continued_error_then_continues() {
        use crate::api::more_results::sql_more_results;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_rowset(&h, true);
        let (mut first, mut second) = ([0_i32], [0_i32]);
        let (mut first_ind, mut second_ind) = ([0 as SqlLen], [0 as SqlLen]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);
        bind_int_column(&h, 2, &mut second, &mut second_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(wire_owner(&h), Some(h.stmt));
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert_eq!(last_state(&h), SQLSTATE_24000);

        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(first[0], 42);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
        assert_eq!(wire_owner(&h), None);
    }

    /// With nothing after the failed statement, SQLMoreResults still reports
    /// its unread error, and the batch is over. msodbcsql returns SQL_NO_DATA
    /// and keeps the connection busy (docs/parity-deviations.md).
    #[test]
    fn more_results_reports_a_deferred_error_that_ends_the_batch() {
        use crate::api::more_results::sql_more_results;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_procedure_rowset(&h, false);
        let _buffers = bind_two_int_columns(&h);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(wire_owner(&h), None);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
    }

    /// A SQL Server error that the fetch reads itself ends only the row set,
    /// even when it ends the batch: the cursor stays open, so the next fetch
    /// reports SQL_NO_DATA (msodbcsql 18.07.0001).
    #[test]
    fn fetch_that_reads_an_error_ending_the_batch_keeps_the_cursor() {
        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_rowset(&h, false);
        let (mut first, mut first_ind) = ([0_i32], [0 as SqlLen]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(wire_owner(&h), None);
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
    }

    /// Buffers for two bound integer columns, boxed so the bound addresses stay
    /// put.
    struct TwoIntColumns {
        first: [i32; 1],
        second: [i32; 1],
        first_ind: [SqlLen; 1],
        second_ind: [SqlLen; 1],
    }

    fn bind_two_int_columns(h: &TestHandles) -> Box<TwoIntColumns> {
        let mut columns = Box::new(TwoIntColumns {
            first: [0],
            second: [0],
            first_ind: [0],
            second_ind: [0],
        });
        let TwoIntColumns {
            first,
            second,
            first_ind,
            second_ind,
        } = &mut *columns;
        bind_int_column(h, 1, first, first_ind);
        bind_int_column(h, 2, second, second_ind);
        columns
    }

    /// Inside a procedure the failed row set ends on DONEINPROC, and the
    /// RETURNSTATUS and DONEPROC after it end the batch. The read-ahead past the
    /// row reads them, so the connection is free before the error is reported;
    /// msodbcsql 18.07.0001 frees it one fetch later, as it does for an error
    /// that aborts the batch. The fetches report the same in both: the error,
    /// then SQL_NO_DATA from the open cursor.
    #[test]
    fn bound_fetch_releases_a_procedure_its_failed_row_set_ends() {
        use crate::api::more_results::sql_more_results;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_procedure_rowset(&h, false);
        let buffers = bind_two_int_columns(&h);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!((buffers.first[0], buffers.second[0]), (1, 1));
        assert!(!posted_native(&h, 8134));
        assert_eq!(wire_owner(&h), None);
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
    }

    /// The same for a block fetch, whose rows come back with SQL_SUCCESS.
    #[test]
    fn block_fetch_releases_a_procedure_its_failed_row_set_ends() {
        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_procedure_rowset(&h, false);
        set_row_array_size(&h, 10);
        let mut fetched: SqlULen = 99;
        set_rows_fetched_ptr(&h, &mut fetched);
        let (mut first, mut second) = ([0_i32; 10], [0_i32; 10]);
        let (mut first_ind, mut second_ind) = ([0 as SqlLen; 10], [0 as SqlLen; 10]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);
        bind_int_column(&h, 2, &mut second, &mut second_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!((fetched, first[0]), (1, 1));
        assert_eq!(wire_owner(&h), None);
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert_eq!(fetched, 0);
        assert!(posted_native(&h, 8134));
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
    }

    /// And for a fetch that reads the error itself because no read-ahead ran.
    #[test]
    fn fetch_that_reads_a_failed_procedure_row_set_releases_the_batch() {
        use crate::api::more_results::sql_more_results;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_procedure_rowset(&h, false);
        let (mut first, mut first_ind) = ([0_i32], [0 as SqlLen]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(wire_owner(&h), Some(h.stmt));
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(wire_owner(&h), None);
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
    }

    /// A batch that goes on after the procedure stays reserved once the
    /// procedure's tail is read, and SQLMoreResults reaches the next statement.
    #[test]
    fn a_failed_procedure_row_set_keeps_a_batch_that_goes_on() {
        use crate::api::more_results::sql_more_results;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_procedure_rowset(&h, true);
        let buffers = bind_two_int_columns(&h);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(wire_owner(&h), Some(h.stmt));
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
        assert_eq!(wire_owner(&h), Some(h.stmt));
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(buffers.first[0], 42);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
        assert_eq!(wire_owner(&h), None);
    }

    /// A later statement of the procedure can still be running when the failed
    /// row set's DONEINPROC arrives. The read-ahead waits only briefly for the
    /// procedure's tail, so the row comes back, the batch stays reserved, and
    /// SQLMoreResults reaches the later result.
    #[test]
    fn a_delayed_procedure_tail_keeps_the_batch_for_more_results() {
        use crate::api::more_results::sql_more_results;
        use mssql_tds::test_client_support::{
            col_metadata, done_in_proc_more, done_in_proc_more_error, done_proc_no_more,
            return_status,
        };

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_statement_pausing(
            &h,
            vec![
                done_in_proc_more_error(),
                col_metadata(int_columns(1)),
                done_in_proc_more(),
                return_status(0),
                done_proc_no_more(),
            ],
            Some(1),
        );
        let buffers = bind_two_int_columns(&h);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(wire_owner(&h), Some(h.stmt));
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert!(posted_native(&h, 8134));
        assert_eq!(fetch_next(&h), SQL_NO_DATA);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(buffers.first[0], 42);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
        assert_eq!(wire_owner(&h), None);
    }

    /// A failure reading the procedure's tail ends the batch and decides
    /// whether the connection survives, so it is what the next fetch reports
    /// in place of the statement's error.
    #[test]
    fn a_failure_completing_a_failed_row_set_is_deferred_in_its_place() {
        use mssql_tds::test_client_support::done_in_proc_more_error;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_statement(&h, vec![done_in_proc_more_error()]);
        let _buffers = bind_two_int_columns(&h);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(wire_owner(&h), None);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = stmt.inner.lock().unwrap();
            assert!(matches!(
                s.pending_fetch_error,
                Some(TdsError::ConnectionClosed(_))
            ));
            assert!(s.batch_exhausted);
        }
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert!(!posted_native(&h, 8134));
        assert_eq!(last_state(&h), SQLSTATE_08S01);
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert_eq!(last_state(&h), SQLSTATE_24000, "nothing resumes after it");
    }

    /// With no rows to return, the fetch reports both errors, in wire order.
    #[test]
    fn a_failure_completing_a_failed_row_set_follows_its_error() {
        use mssql_tds::test_client_support::done_in_proc_more_error;

        let h = TestHandles::with_env_dbc_stmt();
        position_on_failing_statement(&h, vec![done_in_proc_more_error()]);
        let (mut first, mut first_ind) = ([0_i32], [0 as SqlLen]);
        bind_int_column(&h, 1, &mut first, &mut first_ind);

        assert_eq!(fetch_next(&h), SQL_SUCCESS);
        assert_eq!(fetch_next(&h), SQL_ERROR);
        assert_eq!(wire_owner(&h), None);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        assert_eq!(s.diag_records.len(), 2);
        assert_eq!(s.diag_records[0].native_error, 8134);
        assert!(!s.has_state(STMT_STATE_CURSOR_OPEN));
    }

    /// Row-wise binding is not implemented, and reporting HYC00 is better than
    /// filling the application's struct array as if it were column-wise.
    #[test]
    fn row_wise_binding_is_rejected() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        assert_eq!(
            unsafe {
                crate::api::set_stmt_attr::sql_set_stmt_attr_w(
                    h.stmt,
                    SQL_ATTR_ROW_BIND_TYPE,
                    64 as SqlPointer, // a row-struct size
                    0,
                )
            },
            SQL_SUCCESS
        );
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        assert_eq!(s.diag_records.last().unwrap().sql_state, *b"HYC00");
        assert!(
            !s.has_state(STMT_STATE_FETCH_IN_PROGRESS),
            "the refusal must release the fetch claim"
        );
    }

    /// The ARD's `SQL_DESC_BIND_TYPE` reaches the same refusal.
    #[test]
    fn row_wise_binding_through_the_ard_is_rejected_too() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        assert_eq!(
            unsafe {
                crate::api::set_desc_field::sql_set_desc_field_w(
                    h.ard(),
                    0,
                    SQL_DESC_BIND_TYPE as SqlSmallInt,
                    64 as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) },
            SQL_ERROR
        );
        assert_eq!(last_state(&h), *b"HYC00");
    }

    /// An application may pass BufferLength 0 for a fixed-width target, so the
    /// stride has to come from the C type in that case.
    #[test]
    fn element_stride_falls_back_to_the_c_type_size() {
        assert_eq!(element_stride(SQL_C_SLONG, 0), 4);
        assert_eq!(element_stride(SQL_C_SBIGINT, 0), 8);
        assert_eq!(element_stride(SQL_C_GUID, 0), 16);
        assert_eq!(element_stride(SQL_C_TYPE_TIMESTAMP, 0), 16);
        assert_eq!(element_stride(SQL_C_SS_TIMESTAMPOFFSET, 0), 20);
        // An explicit buffer length always wins.
        assert_eq!(element_stride(SQL_C_SLONG, 4), 4);
        assert_eq!(element_stride(SQL_C_CHAR, 32), 32);
        // A character target with no buffer length has nowhere to write.
        assert_eq!(element_stride(SQL_C_CHAR, 0), 0);
    }

    /// Each row lands at its own offset in the bound array, which is the whole
    /// point of a block fetch.
    #[test]
    fn bound_values_land_at_their_row_offset() {
        let mut buf = [0i32; 4];
        let mut ind = [0isize as SqlLen; 4];
        let b = binding(
            1,
            SQL_C_SLONG,
            buf.as_mut_ptr() as SqlPointer,
            0,
            ind.as_mut_ptr(),
        );
        for (row, value) in [10i32, 20, 30].iter().enumerate() {
            let outcome =
                unsafe { deliver_bound(&b, row, 0, &ColumnValues::Int(*value), TextOutput::UTF8) };
            assert!(matches!(outcome, RowOutcome::Success));
        }
        assert_eq!(buf, [10, 20, 30, 0]);
        assert_eq!(ind[0], 4);
    }

    /// `deliver_fixed_bound` is the exact-C-type fast path `write_exact` takes
    /// when the bound type matches (e.g. an int column bound as
    /// `SQL_C_SLONG`), so its length report is just as reachable through a
    /// descriptor-field bind as `deliver_bound`'s. A split `SQL_DESC_INDICATOR_PTR`
    /// / `SQL_DESC_OCTET_LENGTH_PTR` pair must land the size on the octet
    /// pointer and clear any stale `SQL_NULL_DATA` the indicator could still
    /// be holding from an earlier NULL row.
    #[test]
    fn deliver_fixed_bound_reports_the_size_on_the_split_octet_length_pointer() {
        let mut value = 0_i32;
        let mut indicator: SqlLen = SQL_NULL_DATA;
        let mut octet_length: SqlLen = -99;
        let b = ColumnBinding {
            column_number: 1,
            target_type: SQL_C_SLONG,
            target_value_ptr: (&mut value as *mut i32).cast(),
            buffer_length: 0,
            strlen_or_ind_ptr: &mut indicator,
            octet_length_ptr: &mut octet_length,
        };
        let outcome = unsafe { deliver_fixed_bound(&b, 0, 0, 7_i32) };
        assert!(matches!(outcome, RowOutcome::Success));
        assert_eq!(value, 7);
        assert_eq!(octet_length, 4, "the size must land on the octet pointer");
        assert_eq!(
            indicator, 0,
            "a non-NULL value must clear a stale SQL_NULL_DATA on a split indicator"
        );
    }

    /// Same split-pointer contract as above, for the direct-copy character
    /// path `deliver_encoded_string` takes when the wire encoding already
    /// matches the bound C type.
    #[test]
    fn deliver_encoded_string_reports_the_length_on_the_split_octet_length_pointer() {
        let mut buf = [0u8; 8];
        let mut indicator: SqlLen = SQL_NULL_DATA;
        let mut octet_length: SqlLen = -99;
        let b = ColumnBinding {
            column_number: 1,
            target_type: SQL_C_CHAR,
            target_value_ptr: buf.as_mut_ptr().cast(),
            buffer_length: buf.len() as SqlLen,
            strlen_or_ind_ptr: &mut indicator,
            octet_length_ptr: &mut octet_length,
        };
        let outcome = unsafe {
            deliver_encoded_string(
                &b,
                0,
                0,
                Cow::Borrowed(b"hi"),
                EncodingType::Utf8,
                TextOutput::UTF8,
            )
        };
        assert!(matches!(outcome, RowOutcome::Success));
        assert_eq!(&buf[..2], b"hi");
        assert_eq!(octet_length, 2, "the length must land on the octet pointer");
        assert_eq!(
            indicator, 0,
            "a non-NULL value must clear a stale SQL_NULL_DATA on a split indicator"
        );
    }

    /// A split indicator must not be disturbed on a row where the two
    /// pointers happen to alias (the ordinary `SQLBindCol` shape) beyond what
    /// the length write itself does — there is no separate "clear" step
    /// observable in that case since both writes land on the same memory.
    #[test]
    fn a_non_null_value_still_overwrites_an_aliased_indicator_via_the_length_write() {
        let mut value = 0_i32;
        let mut shared: SqlLen = SQL_NULL_DATA;
        let b = ColumnBinding {
            column_number: 1,
            target_type: SQL_C_SLONG,
            target_value_ptr: (&mut value as *mut i32).cast(),
            buffer_length: 0,
            strlen_or_ind_ptr: &mut shared,
            octet_length_ptr: &mut shared,
        };
        let outcome = unsafe { deliver_fixed_bound(&b, 0, 0, 9_i32) };
        assert!(matches!(outcome, RowOutcome::Success));
        assert_eq!(shared, 4, "the aliased pointer ends up holding the length");
    }

    #[test]
    fn bound_row_writer_delivers_borrowed_character_data() {
        let mut narrow = [0u8; 8];
        let mut narrow_ind = [0 as SqlLen; 1];
        let narrow_binding = binding(
            1,
            SQL_C_CHAR,
            narrow.as_mut_ptr() as SqlPointer,
            narrow.len() as SqlLen,
            narrow_ind.as_mut_ptr(),
        );
        let mut wide = [0u16; 8];
        let mut wide_ind = [0 as SqlLen; 1];
        let wide_binding = binding(
            2,
            SQL_C_WCHAR,
            wide.as_mut_ptr() as SqlPointer,
            std::mem::size_of_val(&wide) as SqlLen,
            wide_ind.as_mut_ptr(),
        );
        let bindings = [narrow_binding, wide_binding];
        let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);

        writer.write_string(0, Cow::Borrowed(b"hello"), EncodingType::Utf8);
        writer.write_string(1, Cow::Borrowed(b"h\0i\0"), EncodingType::Utf16);

        assert_eq!(&narrow[..6], b"hello\0");
        assert_eq!(narrow_ind[0], 5);
        assert_eq!(&wide[..3], &[b'h' as u16, b'i' as u16, 0]);
        assert_eq!(wide_ind[0], 4);
        assert!(matches!(writer.outcome, RowOutcome::Success));
        assert_eq!(writer.last_column_read, 2);
    }

    #[test]
    fn bound_row_writer_skips_unbound_columns_without_losing_ordinal() {
        let mut first = [0i32; 1];
        let mut third = [0i32; 1];
        let bindings = [
            binding(
                1,
                SQL_C_SLONG,
                first.as_mut_ptr() as SqlPointer,
                0,
                ptr::null_mut(),
            ),
            binding(
                3,
                SQL_C_SLONG,
                third.as_mut_ptr() as SqlPointer,
                0,
                ptr::null_mut(),
            ),
        ];
        let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);

        writer.write_i32(0, 10);
        writer.write_decimal(1, DecimalParts::new(true, 18, 4, 123_400));
        writer.write_i32(2, 30);

        assert_eq!(first[0], 10);
        assert_eq!(third[0], 30);
        assert_eq!(writer.last_column_read, 3);
    }

    #[test]
    fn typed_bound_success_clears_split_indicator_after_conversion() {
        for (ticks, expected) in [
            (0, RowOutcome::Success),
            (1, RowOutcome::Info(RowIssue::FractionalTruncated)),
        ] {
            let mut output = SqlDateStruct::default();
            let mut indicator = SQL_NULL_DATA;
            let mut length = -99;
            let column = ColumnBinding {
                column_number: 1,
                target_type: SQL_C_TYPE_DATE,
                target_value_ptr: (&mut output as *mut SqlDateStruct).cast(),
                buffer_length: 0,
                strlen_or_ind_ptr: &mut indicator,
                octet_length_ptr: &mut length,
            };
            let value = ColumnValues::DateTime2(SqlDateTime2 {
                days: 0,
                time: SqlTime {
                    time_nanoseconds: ticks,
                    scale: 7,
                },
            });
            assert_eq!(
                unsafe { deliver_bound(&column, 0, 0, &value, TextOutput::UTF8) },
                expected
            );
            assert_eq!(indicator, 0);
            assert_eq!(
                length,
                SqlLen::try_from(size_of::<SqlDateStruct>()).unwrap()
            );
            assert_eq!((output.year, output.month, output.day), (1, 1, 1));
        }
    }

    #[test]
    fn temporal_text_success_clears_split_indicator() {
        let value = ColumnValues::DateTime2(SqlDateTime2 {
            days: 0,
            time: SqlTime {
                time_nanoseconds: 0,
                scale: 0,
            },
        });
        for target in [SQL_C_CHAR, SQL_C_WCHAR] {
            for capacity in [2, 64] {
                let mut output = [0xA5_u8; 64];
                let mut indicator = SQL_NULL_DATA;
                let mut length = -99;
                let column = ColumnBinding {
                    column_number: 1,
                    target_type: target,
                    target_value_ptr: output.as_mut_ptr().cast(),
                    buffer_length: capacity,
                    strlen_or_ind_ptr: &mut indicator,
                    octet_length_ptr: &mut length,
                };
                let expected = if capacity == 2 {
                    RowOutcome::Info(RowIssue::StringTruncated)
                } else {
                    RowOutcome::Success
                };
                assert_eq!(
                    unsafe { deliver_bound(&column, 0, 0, &value, TextOutput::UTF8) },
                    expected
                );
                assert_eq!(indicator, 0);
                assert_eq!(length, if target == SQL_C_WCHAR { 38 } else { 19 });
            }
        }
    }

    #[test]
    fn temporal_overflow_backstop_maps_to_row_error() {
        assert_eq!(
            typed_conv_outcome(Err(ConvError::DatetimeFieldOverflow)),
            RowOutcome::Error(RowIssue::DatetimeFieldOverflow)
        );
    }

    #[test]
    fn bound_temporal_errors_preserve_row_buffers_and_indicators() {
        let midnight = SqlTime {
            time_nanoseconds: 0,
            scale: 7,
        };
        let invalid_scale = SqlTime {
            time_nanoseconds: 0,
            scale: 8,
        };
        let values = [
            ColumnValues::Time(invalid_scale.clone()),
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 0,
                time: invalid_scale.clone(),
            }),
            ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: 0,
                    time: invalid_scale,
                },
                offset: 0,
            }),
            ColumnValues::Time(SqlTime {
                time_nanoseconds: 864_000_000_000,
                scale: 7,
            }),
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 3_652_059,
                time: midnight.clone(),
            }),
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 0,
                time: SqlTime {
                    time_nanoseconds: u64::MAX,
                    scale: 7,
                },
            }),
            ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: 0,
                    time: midnight,
                },
                offset: -1,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: i32::MAX,
                time: 0,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: -53_691,
                time: 0,
            }),
            ColumnValues::SmallDateTime(SqlSmallDateTime {
                days: 0,
                time: 1_440,
            }),
        ];
        let values: Vec<_> = values
            .into_iter()
            .map(|value| {
                (
                    value,
                    RowIssue::InvalidDatetimeFormat,
                    ERR_INVALID_DATETIME_FORMAT,
                )
            })
            .chain([u64::try_from(i64::MAX).unwrap(), u64::MAX].map(|ticks| {
                (
                    ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                        datetime2: SqlDateTime2 {
                            days: 0,
                            time: SqlTime {
                                time_nanoseconds: ticks,
                                scale: 7,
                            },
                        },
                        offset: 1,
                    }),
                    RowIssue::InvalidDatetimeFormat,
                    ERR_INVALID_DATETIME_FORMAT,
                )
            }))
            .collect();

        for target in [
            SQL_C_TYPE_DATE,
            SQL_C_TYPE_TIME,
            SQL_C_TYPE_TIMESTAMP,
            SQL_C_SS_TIME2,
            SQL_C_SS_TIMESTAMPOFFSET,
            SQL_C_CHAR,
            SQL_C_WCHAR,
        ] {
            for (value, issue, expected_diagnostic) in &values {
                let (issue, expected_diagnostic) =
                    if matches!(value, ColumnValues::Time(_)) && target == SQL_C_TYPE_DATE {
                        (RowIssue::Restricted, ERR_RESTRICTED_DATA_TYPE)
                    } else if matches!(target, SQL_C_CHAR | SQL_C_WCHAR) {
                        (RowIssue::Unsupported, ERR_COLUMN_CONVERSION_NOT_IMPLEMENTED)
                    } else {
                        (*issue, *expected_diagnostic)
                    };
                let mut output = [0xA5_u8; 80];
                let mut indicators = [0xA5_u8; 40];
                let mut octet_lengths = [0xB6_u8; 40];
                let column = ColumnBinding {
                    column_number: 2,
                    target_type: target,
                    target_value_ptr: output.as_mut_ptr().cast(),
                    buffer_length: 32,
                    strlen_or_ind_ptr: indicators.as_mut_ptr().cast(),
                    octet_length_ptr: octet_lengths.as_mut_ptr().cast(),
                };
                let bindings = [column];
                let mut writer = BoundRowWriter::new(&bindings, 1, 1, TextOutput::UTF8);
                match value {
                    ColumnValues::Time(value) => writer.write_time(1, value.clone()),
                    ColumnValues::DateTime2(value) => writer.write_datetime2(1, value.clone()),
                    ColumnValues::DateTimeOffset(value) => {
                        writer.write_datetimeoffset(1, value.clone())
                    }
                    ColumnValues::DateTime(value) => writer.write_datetime(1, value.clone()),
                    ColumnValues::SmallDateTime(value) => {
                        writer.write_smalldatetime(1, value.clone())
                    }
                    _ => unreachable!(),
                }
                assert_eq!(
                    writer.outcome,
                    RowOutcome::Error(issue),
                    "{value:?}, target={target}"
                );
                assert_eq!(writer.outcome.status(), SQL_ROW_ERROR);
                assert_eq!(writer.last_column_read, 2);
                assert_eq!(
                    unsafe { deliver_bound(&bindings[0], 1, 1, value, TextOutput::UTF8) },
                    writer.outcome
                );
                assert_eq!(output, [0xA5; 80]);
                assert_eq!(indicators, [0xA5; 40]);
                assert_eq!(octet_lengths, [0xB6; 40]);

                let h = TestHandles::with_env_dbc_stmt();
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                let mut state = stmt.inner.lock().unwrap();
                writer.outcome.issue().unwrap().post(&mut state);
                let diagnostic = state.diag_records.last().unwrap();
                assert_eq!(diagnostic.sql_state, expected_diagnostic.state);
                assert!(diagnostic.message.contains(expected_diagnostic.text));
            }
        }
    }

    #[test]
    fn bound_native_time_to_timestampoffset() {
        use crate::conversion::datetime::current_local_date;

        for use_writer in [false, true] {
            let value = SqlTime {
                time_nanoseconds: 452_961_234_567,
                scale: 7,
            };
            let mut output = SqlSsTimestampoffsetStruct {
                timezone_hour: 12,
                timezone_minute: 34,
                ..Default::default()
            };
            let mut indicator = SQL_NULL_DATA;
            let mut octet_length = -99;
            let length = SqlLen::try_from(std::mem::size_of_val(&output)).unwrap();
            let bindings = [ColumnBinding {
                column_number: 1,
                target_type: SQL_C_SS_TIMESTAMPOFFSET,
                target_value_ptr: (&mut output as *mut SqlSsTimestampoffsetStruct).cast(),
                buffer_length: length,
                strlen_or_ind_ptr: &mut indicator,
                octet_length_ptr: &mut octet_length,
            }];
            let before = current_local_date().unwrap();
            let outcome = if use_writer {
                let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);
                writer.write_time(0, value);
                assert_eq!(writer.last_column_read, 1);
                writer.outcome
            } else {
                unsafe {
                    deliver_bound(
                        &bindings[0],
                        0,
                        0,
                        &ColumnValues::Time(value),
                        TextOutput::UTF8,
                    )
                }
            };
            let after = current_local_date().unwrap();
            assert_eq!(outcome, RowOutcome::Success, "use_writer={use_writer}");
            assert!([before, after].contains(&(output.year, output.month, output.day)));
            assert_eq!((output.hour, output.minute, output.second), (12, 34, 56));
            assert_eq!(output.fraction, 123_456_700);
            assert_eq!((output.timezone_hour, output.timezone_minute), (0, 0));
            assert_eq!(indicator, 0);
            assert_eq!(octet_length, length);
        }
    }

    /// Fit, truncation, empty and length-probe cases through split length pointers.
    #[test]
    fn bound_binary_writes_borrowed_bytes_with_lengths_and_truncation() {
        let truncated = RowOutcome::Info(RowIssue::StringTruncated);
        for (value, buffer_length, expected_slot, outcome) in [
            (
                &[1u8, 2, 3][..],
                4,
                &[1u8, 2, 3, 0xA5][..],
                RowOutcome::Success,
            ),
            (&[1, 2, 3, 4, 5, 6][..], 4, &[1, 2, 3, 4][..], truncated),
            (&[][..], 4, &[0xA5; 4][..], RowOutcome::Success),
            (&[9, 9][..], 0, &[][..], truncated),
        ] {
            let stride = buffer_length as usize;
            let mut data = [0xA5_u8; 16];
            let mut indicators = [SQL_NULL_DATA; 2];
            let mut octet_lengths: [SqlLen; 2] = [-7; 2];
            let bindings = [ColumnBinding {
                column_number: 1,
                target_type: SQL_C_BINARY,
                target_value_ptr: data.as_mut_ptr().cast(),
                buffer_length,
                strlen_or_ind_ptr: indicators.as_mut_ptr(),
                octet_length_ptr: octet_lengths.as_mut_ptr(),
            }];
            let mut writer = BoundRowWriter::new(&bindings, 1, 0, TextOutput::UTF8);
            writer.write_bytes(0, Cow::Borrowed(value));

            assert_eq!(writer.outcome, outcome, "{value:?} into {buffer_length}");
            assert_eq!(writer.last_column_read, 1);
            assert_eq!(&data[stride..stride + expected_slot.len()], expected_slot);
            assert!(
                data[..stride]
                    .iter()
                    .chain(&data[2 * stride..])
                    .all(|b| *b == 0xA5),
                "only row 1's slot may change"
            );
            assert_eq!(indicators, [SQL_NULL_DATA, 0]);
            assert_eq!(octet_lengths, [-7, value.len() as SqlLen]);
        }

        let mut text = [0xA5_u8; 16];
        let mut indicator: SqlLen = 0;
        let bindings = [binding(
            1,
            SQL_C_CHAR,
            text.as_mut_ptr().cast(),
            16,
            &mut indicator,
        )];
        let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);
        writer.write_bytes(0, Cow::Borrowed(&[0x01, 0xAB]));
        assert_eq!(writer.outcome, RowOutcome::Success);
        assert_eq!(&text[..5], b"01AB\0");
        assert_eq!(indicator, 4);
    }

    /// `SQL_ATTR_ROW_BIND_OFFSET_PTR` displaces the data, indicator and
    /// octet-length pointers by the same byte count.
    #[test]
    fn bound_binary_honors_the_row_bind_offset() {
        let offset = std::mem::size_of::<SqlLen>();
        let stride = 4;
        let mut data = [0xA5_u8; 32];
        let mut indicators = [SQL_NULL_DATA; 3];
        let mut octet_lengths: [SqlLen; 3] = [-7; 3];
        let bindings = [ColumnBinding {
            column_number: 1,
            target_type: SQL_C_BINARY,
            target_value_ptr: data.as_mut_ptr().cast(),
            buffer_length: stride as SqlLen,
            strlen_or_ind_ptr: indicators.as_mut_ptr(),
            octet_length_ptr: octet_lengths.as_mut_ptr(),
        }];

        let mut writer = BoundRowWriter::new(&bindings, 1, offset, TextOutput::UTF8);
        writer.write_bytes(0, Cow::Borrowed(&[1, 2, 3]));

        assert_eq!(writer.outcome, RowOutcome::Success);
        let slot = offset + stride;
        assert_eq!(&data[slot..slot + stride], &[1, 2, 3, 0xA5]);
        assert!(
            data[..slot]
                .iter()
                .chain(&data[slot + stride..])
                .all(|b| *b == 0xA5),
            "only the displaced row 1 slot may change"
        );
        assert_eq!(indicators, [SQL_NULL_DATA, SQL_NULL_DATA, 0]);
        assert_eq!(octet_lengths, [-7, -7, 3]);
    }

    #[test]
    fn bound_row_writer_matches_established_conversion_path() {
        macro_rules! check {
            ($target:expr, $target_rust_type:ty, $column_value:expr, $write:expr) => {{
                let value = $column_value;
                let mut direct_data = [0xA5_u8; 256];
                let mut baseline_data = direct_data;
                let mut direct_ind = [0xA5_u8; 32];
                let mut baseline_ind = direct_ind;
                let direct_binding = binding(
                    1,
                    $target,
                    unsafe { direct_data.as_mut_ptr().add(1) }.cast(),
                    64,
                    unsafe { direct_ind.as_mut_ptr().add(1) }.cast(),
                );
                let baseline_binding = binding(
                    1,
                    $target,
                    unsafe { baseline_data.as_mut_ptr().add(1) }.cast(),
                    64,
                    unsafe { baseline_ind.as_mut_ptr().add(1) }.cast(),
                );
                let bindings = [direct_binding];
                let mut writer = BoundRowWriter::new(&bindings, 1, 1, TextOutput::UTF8);

                $write(&mut writer);
                let expected =
                    unsafe { deliver_bound(&baseline_binding, 1, 1, &value, TextOutput::UTF8) };
                let slot_offset = 2 + element_stride($target, 64);
                let direct_value = unsafe {
                    direct_data
                        .as_ptr()
                        .add(slot_offset)
                        .cast::<$target_rust_type>()
                        .read_unaligned()
                };
                let baseline_value = unsafe {
                    baseline_data
                        .as_ptr()
                        .add(slot_offset)
                        .cast::<$target_rust_type>()
                        .read_unaligned()
                };

                assert_eq!(writer.outcome, expected);
                assert_eq!(direct_value, baseline_value);
                assert_eq!(direct_ind, baseline_ind);
            }};
        }

        check!(
            SQL_C_BIT,
            u8,
            ColumnValues::Bit(true),
            |w: &mut BoundRowWriter<'_>| w.write_bool(0, true)
        );
        check!(
            SQL_C_UTINYINT,
            u8,
            ColumnValues::TinyInt(0xFE),
            |w: &mut BoundRowWriter<'_>| w.write_u8(0, 0xFE)
        );
        check!(
            SQL_C_SSHORT,
            i16,
            ColumnValues::SmallInt(-1234),
            |w: &mut BoundRowWriter<'_>| w.write_i16(0, -1234)
        );
        check!(
            SQL_C_SLONG,
            i32,
            ColumnValues::Int(-123_456),
            |w: &mut BoundRowWriter<'_>| w.write_i32(0, -123_456)
        );
        check!(
            SQL_C_SBIGINT,
            i64,
            ColumnValues::BigInt(-9_876_543_210),
            |w: &mut BoundRowWriter<'_>| w.write_i64(0, -9_876_543_210)
        );
        check!(
            SQL_C_FLOAT,
            f32,
            ColumnValues::Real(12.5),
            |w: &mut BoundRowWriter<'_>| w.write_f32(0, 12.5)
        );
        check!(
            SQL_C_DOUBLE,
            f64,
            ColumnValues::Float(-42.25),
            |w: &mut BoundRowWriter<'_>| w.write_f64(0, -42.25)
        );

        let date = SqlDate::create(738_000).unwrap();
        check!(
            SQL_C_TYPE_DATE,
            SqlDateStruct,
            ColumnValues::Date(date.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_date(0, date.clone())
        );
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::Date(date.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_date(0, date.clone())
        );
        let time = SqlTime {
            time_nanoseconds: 452_961_234_567,
            scale: 7,
        };
        check!(
            SQL_C_SS_TIME2,
            SqlSsTime2Struct,
            ColumnValues::Time(time.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_time(0, time.clone())
        );
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::Time(time.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_time(0, time.clone())
        );
        let datetime2 = SqlDateTime2 {
            days: 738_000,
            time: time.clone(),
        };
        check!(
            SQL_C_TYPE_TIMESTAMP,
            SqlTimestampStruct,
            ColumnValues::DateTime2(datetime2.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_datetime2(0, datetime2.clone())
        );
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::DateTime2(datetime2.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_datetime2(0, datetime2.clone())
        );
        let datetimeoffset = SqlDateTimeOffset {
            datetime2: datetime2.clone(),
            offset: -420,
        };
        check!(
            SQL_C_SS_TIMESTAMPOFFSET,
            SqlSsTimestampoffsetStruct,
            ColumnValues::DateTimeOffset(datetimeoffset.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_datetimeoffset(0, datetimeoffset.clone())
        );
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::DateTimeOffset(datetimeoffset.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_datetimeoffset(0, datetimeoffset.clone())
        );
        let uuid = Uuid::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
        check!(
            SQL_C_GUID,
            SqlGuid,
            ColumnValues::Uuid(uuid),
            |w: &mut BoundRowWriter<'_>| w.write_uuid(0, uuid)
        );
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::Uuid(uuid),
            |w: &mut BoundRowWriter<'_>| w.write_uuid(0, uuid)
        );

        let decimal = DecimalParts::new(true, 18, 4, 1_234_500);
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::Decimal(decimal),
            |w: &mut BoundRowWriter<'_>| w.write_decimal(0, decimal)
        );
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::Numeric(decimal),
            |w: &mut BoundRowWriter<'_>| w.write_numeric(0, decimal)
        );
        check!(
            SQL_C_SBIGINT,
            i64,
            ColumnValues::Int(-123_456),
            |w: &mut BoundRowWriter<'_>| w.write_i32(0, -123_456)
        );
        check!(
            SQL_C_SSHORT,
            i16,
            ColumnValues::BigInt(i64::MAX),
            |w: &mut BoundRowWriter<'_>| w.write_i64(0, i64::MAX)
        );
        check!(
            SQL_C_SLONG,
            i32,
            ColumnValues::Null,
            |w: &mut BoundRowWriter<'_>| w.write_null(0)
        );
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::Bytes(vec![1, 2, 3]),
            |w: &mut BoundRowWriter<'_>| w.write_bytes(0, Cow::Borrowed(&[1, 2, 3]))
        );
        let datetime = SqlDateTime {
            days: 45_000,
            time: 12_345,
        };
        check!(
            SQL_C_TYPE_TIMESTAMP,
            SqlTimestampStruct,
            ColumnValues::DateTime(datetime.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_datetime(0, datetime.clone())
        );
        let smalldatetime = SqlSmallDateTime {
            days: 45_000,
            time: 754,
        };
        check!(
            SQL_C_TYPE_TIMESTAMP,
            SqlTimestampStruct,
            ColumnValues::SmallDateTime(smalldatetime.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_smalldatetime(0, smalldatetime.clone())
        );
        let money = SqlMoney {
            lsb_part: 123_450,
            msb_part: 0,
        };
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::Money(money.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_money(0, money.clone())
        );
        let smallmoney = SqlSmallMoney { int_val: -123_450 };
        check!(
            SQL_C_CHAR,
            [u8; 64],
            ColumnValues::SmallMoney(smallmoney.clone()),
            |w: &mut BoundRowWriter<'_>| w.write_smallmoney(0, smallmoney.clone())
        );
    }

    /// Decimal, numeric, money and smallmoney values at the scale, magnitude
    /// and sign boundaries of their text: scale 0 (no point), scale 38, scales
    /// past the 45 `format_into` clamps to, zero, negative zero and sub-one.
    fn exact_numeric_values() -> Vec<ColumnValues> {
        let mut values = Vec::new();
        for scale in [0_u8, 1, 4, 10, 37, 38, 45, 255] {
            let digits = u32::from(scale.min(38));
            for magnitude in [
                0,
                1,
                5,
                10_u128.pow(digits) - 1,
                10_u128.pow(digits),
                12_345_678,
                10_u128.pow(38) - 1,
            ] {
                for is_positive in [true, false] {
                    let parts = DecimalParts::new(is_positive, 38, scale, magnitude);
                    values.push(ColumnValues::Decimal(parts));
                    values.push(ColumnValues::Numeric(parts));
                }
            }
        }
        for scaled in [
            0_i64,
            1,
            -1,
            5_000,
            -5_000,
            123_400,
            -123_400,
            i64::MIN,
            i64::MAX,
        ] {
            values.push(ColumnValues::Money(SqlMoney {
                lsb_part: scaled as i32,
                msb_part: (scaled >> 32) as i32,
            }));
        }
        for int_val in [0, 5_000, -123_000, i32::MIN, i32::MAX] {
            values.push(ColumnValues::SmallMoney(SqlSmallMoney { int_val }));
        }
        values.extend([
            ColumnValues::TinyInt(0),
            ColumnValues::TinyInt(u8::MAX),
            ColumnValues::SmallInt(i16::MIN),
            ColumnValues::Int(-1),
            ColumnValues::Int(i32::MAX),
            ColumnValues::BigInt(i64::MIN),
            ColumnValues::Bit(true),
            ColumnValues::Bit(false),
        ]);
        values
    }

    fn write_exact_numeric_value(
        writer: &mut BoundRowWriter<'_>,
        col: usize,
        value: &ColumnValues,
    ) {
        match value {
            ColumnValues::Decimal(parts) => writer.write_decimal(col, *parts),
            ColumnValues::Numeric(parts) => writer.write_numeric(col, *parts),
            ColumnValues::Money(money) => writer.write_money(col, money.clone()),
            ColumnValues::SmallMoney(money) => writer.write_smallmoney(col, money.clone()),
            ColumnValues::TinyInt(x) => writer.write_u8(col, *x),
            ColumnValues::SmallInt(x) => writer.write_i16(col, *x),
            ColumnValues::Int(x) => writer.write_i32(col, *x),
            ColumnValues::BigInt(x) => writer.write_i64(col, *x),
            ColumnValues::Bit(x) => writer.write_bool(col, *x),
            _ => unreachable!("not an exact numeric"),
        }
    }

    /// Everything one bound delivery can touch, captured for comparison.
    #[derive(Debug, PartialEq)]
    struct BoundCell {
        outcome: RowOutcome,
        data: Vec<u8>,
        indicators: [SqlLen; 4],
        octet_lengths: [SqlLen; 4],
    }

    #[derive(Clone, Copy, Debug)]
    enum Pointers {
        /// Indicator and octet length at different addresses, both holding a
        /// stale `SQL_NULL_DATA`, displaced by one `SqlLen` and written at row 1.
        Split,
        NullTarget,
        NullLengths,
    }

    /// Delivers `value` into row 1 of a binding displaced by one `SqlLen`,
    /// through the writer when `writer` is set and `deliver_bound` otherwise,
    /// returning the captured buffers and the allocations the delivery made
    /// (None under Miri, which counts nothing).
    fn deliver_exact_numeric_cell(
        value: &ColumnValues,
        target_type: SqlSmallInt,
        buffer_length: SqlLen,
        text_output: TextOutput,
        pointers: Pointers,
        writer: bool,
    ) -> (BoundCell, Option<usize>) {
        let bind_offset = std::mem::size_of::<SqlLen>();
        let stride = element_stride(target_type, buffer_length);
        let mut data = vec![0xA5_u8; bind_offset + 3 * stride + 8];
        let mut indicators = [SQL_NULL_DATA; 4];
        let mut octet_lengths: [SqlLen; 4] = [-7; 4];
        let binding = ColumnBinding {
            column_number: 1,
            target_type,
            target_value_ptr: match pointers {
                Pointers::NullTarget => ptr::null_mut(),
                _ => data.as_mut_ptr().cast(),
            },
            buffer_length,
            strlen_or_ind_ptr: match pointers {
                Pointers::NullLengths => ptr::null_mut(),
                _ => indicators.as_mut_ptr(),
            },
            octet_length_ptr: match pointers {
                Pointers::NullLengths => ptr::null_mut(),
                _ => octet_lengths.as_mut_ptr(),
            },
        };
        let bindings = [binding];
        let (outcome, allocations) = if writer {
            let mut row = BoundRowWriter::new(&bindings, 1, bind_offset, text_output);
            let ((), allocations) =
                allocations_during(|| write_exact_numeric_value(&mut row, 0, value));
            assert_eq!(row.last_column_read, 1);
            (row.outcome, allocations)
        } else {
            allocations_during(|| unsafe {
                deliver_bound(&bindings[0], 1, bind_offset, value, text_output)
            })
        };
        let cell = BoundCell {
            outcome,
            data,
            indicators,
            octet_lengths,
        };
        (cell, allocations)
    }

    /// Every number type through the row writer, across every buffer size around
    /// its text, both character targets, displaced split pointers, a null target
    /// and null length pointers, under UTF-8 and CP1252 clients. The text that
    /// fits is checked against `reference_text`, which shares nothing with the
    /// stack renderer; the truncated shapes are pinned against msodbcsql by
    /// `fit_text_matches_msodbcsql` and the literal tests below. No delivery
    /// may allocate.
    #[test]
    #[cfg_attr(miri, ignore = "allocations are not counted under Miri")]
    fn bound_row_writer_delivers_numbers_from_the_stack() {
        let (_, counted) = allocations_during(|| String::from("counter check"));
        assert!(
            counted.is_some_and(|n| n > 0),
            "the allocation counter works"
        );
        let bind_offset = std::mem::size_of::<SqlLen>();
        let mut fitting = 0_usize;
        for value in exact_numeric_values() {
            let text = reference_text(&value);
            for target_type in [SQL_C_CHAR, SQL_C_WCHAR] {
                let unit = if target_type == SQL_C_WCHAR { 2 } else { 1 };
                let full = unit * (text.len() as SqlLen + 1);
                for buffer_length in (0..=full + 1).chain([128]) {
                    for text_output in [TextOutput::UTF8, client_output(1252, true)] {
                        let pointers: &[Pointers] = if buffer_length == full {
                            &[Pointers::Split, Pointers::NullTarget, Pointers::NullLengths]
                        } else {
                            &[Pointers::Split]
                        };
                        for &pointers in pointers {
                            let case = format!(
                                "{value:?} into {target_type} {buffer_length} under code page {}, {pointers:?}",
                                text_output.encoding.code_page()
                            );
                            let (cell, allocations) = deliver_exact_numeric_cell(
                                &value,
                                target_type,
                                buffer_length,
                                text_output,
                                pointers,
                                true,
                            );
                            assert_eq!(allocations, Some(0), "{case}");
                            let fits = buffer_length >= full;
                            if !fits && !matches!(pointers, Pointers::NullTarget) {
                                continue;
                            }
                            let mut expected = BoundCell {
                                outcome: RowOutcome::Success,
                                data: vec![0xA5; cell.data.len()],
                                indicators: [SQL_NULL_DATA; 4],
                                octet_lengths: [-7; 4],
                            };
                            match pointers {
                                Pointers::NullTarget => {
                                    expected.outcome = RowOutcome::Info(RowIssue::StringTruncated);
                                }
                                _ => {
                                    let slot =
                                        bind_offset + element_stride(target_type, buffer_length);
                                    let written: Vec<u8> = text
                                        .bytes()
                                        .chain([0])
                                        .flat_map(|b| if unit == 2 { vec![b, 0] } else { vec![b] })
                                        .collect();
                                    expected.data[slot..slot + written.len()]
                                        .copy_from_slice(&written);
                                }
                            }
                            if !matches!(pointers, Pointers::NullLengths) {
                                expected.indicators[2] = 0;
                                expected.octet_lengths[2] = text.len() as SqlLen * unit;
                            }
                            assert_eq!(cell, expected, "{case}");
                            fitting += 1;
                        }
                    }
                }
            }
        }
        assert!(fitting > 1_000, "{fitting}");
    }

    /// A narrow client whose text is not ASCII keeps the plain truncation:
    /// UTF-32LE text, its full length, and `01004` rather than `22003`.
    #[cfg(unix)]
    #[test]
    fn non_ascii_narrow_client_keeps_plain_numeric_truncation() {
        let utf32 =
            |s: &str| -> Vec<u8> { s.chars().flat_map(|c| u32::from(c).to_le_bytes()).collect() };
        let value = ColumnValues::Int(12_345);
        for (buffer_length, outcome, shown) in [
            (24, RowOutcome::Success, "12345"),
            (12, RowOutcome::Info(RowIssue::StringTruncated), "12"),
        ] {
            let mut data = [0xA5_u8; 32];
            let mut length: SqlLen = -7;
            let binding = binding(
                1,
                SQL_C_CHAR,
                data.as_mut_ptr().cast(),
                buffer_length,
                &mut length,
            );
            let delivered =
                unsafe { deliver_bound_value(&binding, &value, client_output(12000, false)) };
            assert_eq!(delivered, outcome, "{buffer_length}");
            assert_eq!(length, 20, "{buffer_length}");
            let expected = utf32(shown);
            assert_eq!(&data[..expected.len()], expected, "{buffer_length}");
        }
    }
    /// A numeric's truncation is merged into the row's outcome, not replaced by
    /// the next numeric column's success.
    #[test]
    fn bound_row_writer_keeps_an_exact_numeric_truncation_for_the_row() {
        let mut short = [0xA5_u8; 4];
        let mut wide = [0xA5_u8; 32];
        let (mut short_len, mut wide_len): (SqlLen, SqlLen) = (0, 0);
        let bindings = [
            binding(1, SQL_C_CHAR, short.as_mut_ptr().cast(), 4, &mut short_len),
            binding(2, SQL_C_CHAR, wide.as_mut_ptr().cast(), 32, &mut wide_len),
        ];
        let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);
        writer.write_decimal(0, DecimalParts::new(true, 18, 4, 123_456_789));
        writer.write_money(
            1,
            SqlMoney {
                lsb_part: 70_000,
                msb_part: 0,
            },
        );
        assert_eq!(writer.outcome, RowOutcome::Info(RowIssue::StringTruncated));
        assert_eq!(&wide[..8], b"7.0000\0\xA5");
    }

    /// The equivalence sweep cannot see pointer arithmetic that the writer and
    /// `deliver_bound` share, so this pins it with literal bytes: row 1 of a
    /// binding displaced by one `SqlLen`, with split indicator and length
    /// pointers both holding a stale `SQL_NULL_DATA`, through both paths.
    #[test]
    fn exact_numeric_text_lands_in_the_displaced_row() {
        let value = ColumnValues::Decimal(DecimalParts::new(true, 18, 4, 123_400));
        let ok = RowOutcome::Success;
        let truncated = RowOutcome::Info(RowIssue::StringTruncated);
        let out_of_range = RowOutcome::Error(RowIssue::OutOfRange);
        for (target, buffer_length, outcome, text, length) in [
            (SQL_C_CHAR, 6, ok, Some("12.34"), 5),
            (SQL_C_CHAR, 4, truncated, Some("12"), 7),
            (SQL_C_CHAR, 1, out_of_range, None, 0),
            (SQL_C_WCHAR, 12, ok, Some("12.34"), 10),
            (SQL_C_WCHAR, 8, truncated, Some("12"), 14),
            (SQL_C_WCHAR, 2, out_of_range, None, 0),
        ] {
            let bind_offset = std::mem::size_of::<SqlLen>();
            let stride = buffer_length as usize;
            let mut data = vec![0xA5_u8; bind_offset + 3 * stride + 8];
            let mut indicators = [SQL_NULL_DATA; 4];
            let mut octet_lengths: [SqlLen; 4] = [-7; 4];
            if let Some(text) = text {
                let slot = bind_offset + stride;
                let written: Vec<u8> = if target == SQL_C_WCHAR {
                    text.bytes().chain([0]).flat_map(|b| [b, 0]).collect()
                } else {
                    text.bytes().chain([0]).collect()
                };
                data[slot..slot + written.len()].copy_from_slice(&written);
                indicators[2] = 0;
                octet_lengths[2] = length;
            }
            let expected = BoundCell {
                outcome,
                data,
                indicators,
                octet_lengths,
            };
            for writer in [true, false] {
                let (cell, _) = deliver_exact_numeric_cell(
                    &value,
                    target,
                    buffer_length,
                    TextOutput::UTF8,
                    Pointers::Split,
                    writer,
                );
                assert_eq!(
                    cell, expected,
                    "{target} into {buffer_length}, writer {writer}"
                );
            }
        }
    }

    /// msodbcsql's outcomes (see `fit_text`) as an application sees them
    /// through both character targets, and what a `22003` leaves behind.
    #[test]
    fn bound_row_writer_truncates_exact_numerics_like_msodbcsql() {
        let decimal = |text: &str, scale| {
            ColumnValues::Decimal(DecimalParts::from_string(text, 38, scale).unwrap())
        };
        let money = |scaled: i32| {
            ColumnValues::Money(SqlMoney {
                lsb_part: scaled,
                msb_part: scaled >> 31,
            })
        };
        let fits = RowOutcome::Success;
        let truncated = RowOutcome::Info(RowIssue::StringTruncated);
        let out_of_range = RowOutcome::Error(RowIssue::OutOfRange);
        let cases = [
            // Trailing fractional zeros give way before anything else does.
            (decimal("12.3400", 4), SQL_C_CHAR, 6, fits, Some("12.34"), 5),
            (
                decimal("12.3400", 4),
                SQL_C_CHAR,
                7,
                fits,
                Some("12.340"),
                6,
            ),
            (
                decimal("1234567.0000", 4),
                SQL_C_CHAR,
                9,
                fits,
                Some("1234567"),
                7,
            ),
            // A decimal's truncated prefix drops a trailing point; money's keeps it.
            (
                decimal("12.3400", 4),
                SQL_C_CHAR,
                4,
                truncated,
                Some("12"),
                7,
            ),
            (money(123_400), SQL_C_CHAR, 4, truncated, Some("12."), 7),
            // Decimal integer digits may be cut while a fraction remains; money's
            // may not.
            (
                decimal("123.4567", 4),
                SQL_C_CHAR,
                3,
                truncated,
                Some("12"),
                8,
            ),
            (money(1_234_567), SQL_C_CHAR, 3, out_of_range, None, 0),
            (
                decimal("1234567.0000", 4),
                SQL_C_CHAR,
                7,
                out_of_range,
                None,
                0,
            ),
            (decimal("12.3400", 4), SQL_C_CHAR, 1, out_of_range, None, 0),
            (decimal("12.3400", 4), SQL_C_CHAR, 0, out_of_range, None, 0),
            // Sub-one values in the smallest buffers.
            (decimal("0.5", 4), SQL_C_CHAR, 2, truncated, Some("0"), 5),
            (
                decimal("-0.1234", 4),
                SQL_C_CHAR,
                3,
                truncated,
                Some("0"),
                6,
            ),
            (decimal("0", 4), SQL_C_CHAR, 2, fits, Some("0"), 1),
            // The same rules in UTF-16 units, lengths in bytes.
            (
                decimal("12.3400", 4),
                SQL_C_WCHAR,
                12,
                fits,
                Some("12.34"),
                10,
            ),
            (
                decimal("12.3400", 4),
                SQL_C_WCHAR,
                13,
                fits,
                Some("12.34"),
                10,
            ),
            (
                decimal("12.3400", 4),
                SQL_C_WCHAR,
                8,
                truncated,
                Some("12"),
                14,
            ),
            (money(-5_000), SQL_C_WCHAR, 4, truncated, Some("0"), 12),
            (decimal("12.3400", 4), SQL_C_WCHAR, 3, out_of_range, None, 0),
            // Parity deviation 58: msodbcsql returns "12" with SQL_SUCCESS.
            (decimal("12345", 0), SQL_C_WCHAR, 6, out_of_range, None, 0),
            // Integers and bit fit whole or are 22003, on both targets.
            (
                ColumnValues::Int(12_345),
                SQL_C_CHAR,
                6,
                fits,
                Some("12345"),
                5,
            ),
            (
                ColumnValues::Int(12_345),
                SQL_C_CHAR,
                5,
                out_of_range,
                None,
                0,
            ),
            (
                ColumnValues::TinyInt(200),
                SQL_C_WCHAR,
                6,
                out_of_range,
                None,
                0,
            ),
            (
                ColumnValues::BigInt(-1_234_567_890_123),
                SQL_C_WCHAR,
                30,
                fits,
                Some("-1234567890123"),
                28,
            ),
            (
                ColumnValues::BigInt(-1_234_567_890_123),
                SQL_C_WCHAR,
                29,
                out_of_range,
                None,
                0,
            ),
            (ColumnValues::Bit(true), SQL_C_CHAR, 2, fits, Some("1"), 1),
            (
                ColumnValues::Bit(true),
                SQL_C_CHAR,
                1,
                out_of_range,
                None,
                0,
            ),
        ];
        for (value, target, buffer_length, outcome, text, length) in cases {
            let case = format!("{value:?} into {target} {buffer_length}");
            let mut data = [0xA5_u8; 32];
            let mut indicators = [SQL_NULL_DATA, -7];
            let bindings = [ColumnBinding {
                column_number: 1,
                target_type: target,
                target_value_ptr: data.as_mut_ptr().cast(),
                buffer_length,
                strlen_or_ind_ptr: &raw mut indicators[0],
                octet_length_ptr: &raw mut indicators[1],
            }];
            let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);
            write_exact_numeric_value(&mut writer, 0, &value);
            assert_eq!(writer.outcome, outcome, "{case}");
            let Some(text) = text else {
                assert!(data.iter().all(|byte| *byte == 0xA5), "{case}");
                assert_eq!(indicators, [SQL_NULL_DATA, -7], "{case}");
                assert_eq!(
                    unsafe { deliver_bound_value(&bindings[0], &value, TextOutput::UTF8) },
                    out_of_range,
                    "an output parameter converts the same way: {case}"
                );
                continue;
            };
            let expected: Vec<u8> = if target == SQL_C_WCHAR {
                text.bytes().chain([0]).flat_map(|b| [b, 0]).collect()
            } else {
                text.bytes().chain([0]).collect()
            };
            assert_eq!(&data[..expected.len()], expected, "{case}");
            assert_eq!(indicators, [0, length], "{case}");
        }
    }

    #[test]
    fn bound_row_writer_ignores_values_without_a_matching_binding() {
        let mut value = 0_i32;
        let bindings = [binding(
            1,
            SQL_C_SLONG,
            (&mut value as *mut i32).cast(),
            0,
            ptr::null_mut(),
        )];
        let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);

        writer.write_i32(1, 42);
        writer.write_string(2, Cow::Borrowed(b"unused"), EncodingType::Utf8);
        writer.write_xml(3, SqlXml::from("<unused/>".to_string()));
        writer.write_json(4, SqlJson::new(b"{}".to_vec()));
        writer.write_vector(5, SqlVector::try_from_f32(vec![1.0]).unwrap());
        writer.write_variant_base_type(2, TdsDataType::Int4);
        writer.end_row();

        assert_eq!(value, 0);
    }

    #[test]
    fn bound_row_writer_covers_encoded_string_fallback_and_truncation() {
        let mut invalid = [0_u8; 8];
        let invalid_binding = binding(
            1,
            SQL_C_CHAR,
            invalid.as_mut_ptr().cast(),
            invalid.len() as SqlLen,
            ptr::null_mut(),
        );
        let bindings = [invalid_binding];
        let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);
        writer.write_string(0, Cow::Borrowed(&[0x41, 0xFF, 0x42]), EncodingType::Utf8);
        assert_eq!(writer.outcome, RowOutcome::Success);
        assert_eq!(&invalid[..6], "A\u{FFFD}B\0".as_bytes());

        let mut probe = [0_u16; 1];
        let mut probe_indicator = 0;
        let probe_binding = binding(
            1,
            SQL_C_WCHAR,
            probe.as_mut_ptr().cast(),
            0,
            &mut probe_indicator,
        );
        let bindings = [probe_binding];
        let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);
        writer.write_string(0, Cow::Borrowed(b"h\0"), EncodingType::Utf16);
        assert_eq!(writer.outcome, RowOutcome::Info(RowIssue::StringTruncated));
        assert_eq!(probe_indicator, 2);

        let mut truncated = [0_u16; 2];
        let truncated_binding = binding(
            1,
            SQL_C_WCHAR,
            truncated.as_mut_ptr().cast(),
            std::mem::size_of_val(&truncated) as SqlLen,
            ptr::null_mut(),
        );
        let bindings = [truncated_binding];
        let mut writer = BoundRowWriter::new(&bindings, 0, 0, TextOutput::UTF8);
        writer.write_string(0, Cow::Borrowed(b"h\0i\0"), EncodingType::Utf16);
        assert_eq!(truncated, [u16::from(b'h'), 0]);
        assert_eq!(writer.outcome, RowOutcome::Info(RowIssue::StringTruncated));
    }

    #[test]
    fn null_data_descriptors_do_not_reach_encoded_delivery() {
        use mssql_tds::token::tokens::SqlCollation;

        let h = TestHandles::with_env_dbc_stmt();
        let mut indicators = [SQL_NULL_DATA; 4];
        let mut lengths = [-99 as SqlLen; 4];
        let ard = h.ard();
        for (field, value) in [
            (SQL_DESC_CONCISE_TYPE, SQL_C_WCHAR as isize as SqlPointer),
            (SQL_DESC_DATA_PTR, ptr::null_mut()),
            (SQL_DESC_INDICATOR_PTR, indicators.as_mut_ptr().cast()),
            (SQL_DESC_OCTET_LENGTH_PTR, lengths.as_mut_ptr().cast()),
        ] {
            assert_eq!(
                unsafe {
                    crate::api::set_desc_field::sql_set_desc_field_w(
                        ard,
                        1,
                        field as SqlSmallInt,
                        value,
                        0,
                    )
                },
                SQL_SUCCESS
            );
        }
        let descriptor = unsafe { handle_from_raw::<DescHandle>(ard) };
        let bindings = {
            let state = descriptor.inner.lock().unwrap();
            assert!(state.records[0].data_ptr.is_null());
            assert_eq!(
                state.records[0].indicator_ptr,
                indicators.as_mut_ptr().cast()
            );
            assert_eq!(
                state.records[0].octet_length_ptr,
                lengths.as_mut_ptr().cast()
            );
            ColumnBinding::all_from_ard_state(&state)
        };
        assert!(bindings.is_empty());

        let cp1252 = EncodingType::LcidBased(SqlCollation {
            info: 0x0409,
            lcid_language_id: 0x0409,
            col_flags: 0,
            sort_id: 0,
        });
        for (encoding, bytes) in [
            (cp1252, &[0x80][..]),
            (EncodingType::Utf16, &[0x00, 0xD8][..]),
            (EncodingType::Utf8, b"A".as_slice()),
        ] {
            for row in [0, 2] {
                for offset in [0, 1] {
                    let mut writer = BoundRowWriter::new(&bindings, row, offset, TextOutput::UTF8);
                    writer.write_string(0, Cow::Borrowed(bytes), encoding);
                    assert_eq!(writer.outcome, RowOutcome::Success);
                    assert_eq!(writer.last_column_read, 0);
                    assert_eq!(indicators, [SQL_NULL_DATA; 4]);
                    assert_eq!(lengths, [-99; 4]);
                }
            }
        }
    }

    #[test]
    fn cp1252_bound_borrowed_materialized_and_output_slots_match() {
        use mssql_tds::token::tokens::SqlCollation;
        let encoding = EncodingType::LcidBased(SqlCollation {
            info: 0x0409,
            lcid_language_id: 0x0409,
            col_flags: 0,
            sort_id: 0,
        });
        assert!(is_cp1252(&encoding));
        for bytes in [
            (0..=255).cycle().take(769).collect::<Vec<u8>>(),
            b"\xEF\xBB\xBF\xFF\xFE\xFE\xFFA\0".to_vec(),
            vec![],
        ] {
            let units: Vec<u16> = SqlString::decode(&bytes, encoding).encode_utf16().collect();
            assert_eq!(units.len(), bytes.len());
            for capacity in [0, 1, 2, 3, 4, 33, 513, bytes.len() * 2 + 2] {
                for path in 0..3 {
                    let mut output = vec![0xA5_u8; capacity * 2 + 4];
                    let mut lengths = crate::test_support::AlignedBuffer([0xA5_u8; 32]);
                    let mut indicators = crate::test_support::AlignedBuffer([0xA5_u8; 32]);
                    for row in 0..2 {
                        let offset = 1 + row * capacity;
                        let length_offset = 1 + row * size_of::<SqlLen>();
                        let b = ColumnBinding {
                            column_number: 1,
                            target_type: SQL_C_WCHAR,
                            target_value_ptr: output.as_mut_ptr().cast(),
                            buffer_length: capacity as SqlLen,
                            strlen_or_ind_ptr: indicators.0.as_mut_ptr().cast(),
                            octet_length_ptr: lengths.0.as_mut_ptr().cast(),
                        };
                        let value = ColumnValues::String(SqlString::new(bytes.clone(), encoding));
                        let outcome = unsafe {
                            match path {
                                0 => deliver_encoded_string(
                                    &b,
                                    row,
                                    1,
                                    Cow::Borrowed(&bytes),
                                    encoding,
                                    TextOutput::UTF8,
                                ),
                                1 => deliver_bound(&b, row, 1, &value, TextOutput::UTF8),
                                _ => {
                                    let b = ColumnBinding {
                                        target_value_ptr: output.as_mut_ptr().add(offset).cast(),
                                        strlen_or_ind_ptr: indicators
                                            .0
                                            .as_mut_ptr()
                                            .add(length_offset)
                                            .cast(),
                                        octet_length_ptr: lengths
                                            .0
                                            .as_mut_ptr()
                                            .add(length_offset)
                                            .cast(),
                                        ..b
                                    };
                                    deliver_bound_value(&b, &value, TextOutput::UTF8)
                                }
                            }
                        };
                        let copied = units.len().min((capacity / 2).saturating_sub(1));
                        assert_eq!(
                            outcome,
                            if copied < units.len() {
                                RowOutcome::Info(RowIssue::StringTruncated)
                            } else {
                                RowOutcome::Success
                            }
                        );
                        assert_eq!(
                            unsafe {
                                lengths
                                    .0
                                    .as_ptr()
                                    .add(length_offset)
                                    .cast::<SqlLen>()
                                    .read_unaligned()
                            },
                            (units.len() * 2) as SqlLen
                        );
                        assert_eq!(
                            unsafe {
                                indicators
                                    .0
                                    .as_ptr()
                                    .add(length_offset)
                                    .cast::<SqlLen>()
                                    .read_unaligned()
                            },
                            0
                        );
                        if capacity >= 2 {
                            let expected: Vec<u8> = units[..copied]
                                .iter()
                                .copied()
                                .chain(std::iter::once(0))
                                .flat_map(u16::to_ne_bytes)
                                .collect();
                            assert_eq!(&output[offset..offset + expected.len()], &expected);
                        }
                        assert_eq!(output[offset + capacity], 0xA5);
                    }
                    assert_eq!(output[0], 0xA5);
                }
            }
        }
    }

    #[test]
    fn bound_wide_copies_preserve_raw_units_on_both_paths() {
        for units in [
            vec![0xD800_u16],
            vec![0xDC00],
            vec![0xFEFF, 0xFFFE, 0, 0xD800, 0x61, 0xDC00, 0],
            vec![0xD83D, 0xDE00],
            vec![],
        ] {
            let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
            for direct in [false, true] {
                for capacity in [0, 1, 2, units.len() + 1, units.len() + 2] {
                    let mut output = vec![0xAA_u8; 2 * capacity + 3];
                    let mut indicator = [-99; 2];
                    assert!(
                        !output
                            .as_ptr()
                            .wrapping_add(1)
                            .cast::<SqlWChar>()
                            .is_aligned()
                    );
                    let b = binding(
                        1,
                        SQL_C_WCHAR,
                        output.as_mut_ptr().cast(),
                        (capacity * 2) as SqlLen,
                        indicator.as_mut_ptr(),
                    );
                    // Exercise a displaced, potentially unaligned row slot.
                    let outcome = if direct {
                        unsafe {
                            deliver_encoded_string(
                                &b,
                                0,
                                1,
                                Cow::Borrowed(&bytes),
                                EncodingType::Utf16,
                                TextOutput::UTF8,
                            )
                        }
                    } else {
                        unsafe {
                            deliver_bound(
                                &b,
                                0,
                                1,
                                &ColumnValues::String(SqlString::new(
                                    bytes.clone(),
                                    EncodingType::Utf16,
                                )),
                                TextOutput::UTF8,
                            )
                        }
                    };
                    let copied = if units == [0xD83D, 0xDE00] && capacity == 2 {
                        0
                    } else {
                        units.len().min(capacity.saturating_sub(1))
                    };
                    let expected = if copied < units.len() {
                        RowOutcome::Info(RowIssue::StringTruncated)
                    } else {
                        RowOutcome::Success
                    };
                    assert_eq!(outcome, expected);
                    let length = unsafe {
                        indicator
                            .as_ptr()
                            .cast::<u8>()
                            .add(1)
                            .cast::<SqlLen>()
                            .read_unaligned()
                    };
                    assert_eq!(length, bytes.len() as SqlLen);
                    assert_eq!(&output[1..1 + copied * 2], &bytes[..copied * 2]);
                    if capacity > 0 {
                        assert_eq!(&output[1 + copied * 2..3 + copied * 2], &[0, 0]);
                    }
                    assert_eq!(output[0], 0xAA);
                    assert!(output[1 + capacity * 2..].iter().all(|b| *b == 0xAA));
                }
            }
        }
    }

    /// NULL is reported through the indicator; the data slot is left alone for
    /// a fixed-width target.
    #[test]
    fn null_is_reported_through_the_indicator() {
        let mut buf = [7i32; 2];
        let mut ind = [0 as SqlLen; 2];
        let b = binding(
            1,
            SQL_C_SLONG,
            buf.as_mut_ptr() as SqlPointer,
            0,
            ind.as_mut_ptr(),
        );
        let outcome = unsafe { deliver_bound(&b, 1, 0, &ColumnValues::Null, TextOutput::UTF8) };
        assert!(matches!(outcome, RowOutcome::Success));
        assert_eq!(ind[1], SQL_NULL_DATA);
        assert_eq!(buf[1], 7, "a NULL must not disturb the data slot");
    }

    #[test]
    fn null_preserves_character_slots_and_separate_octet_lengths() {
        // Retail 18.6.2.1 / 18.06.0002: BoundNullPreservesSeparateOctetLength
        // verifies the untouched length with split ARD pointers on Linux/unixODBC.
        for target in [SQL_C_CHAR, SQL_C_WCHAR] {
            for capacity in [0, 1, 2, 3, 32] {
                let mut buffer = [0x7Eu8; 66];
                let mut indicators = [-99; 2];
                let mut lengths = [-98; 2];
                let b = ColumnBinding {
                    octet_length_ptr: lengths.as_mut_ptr(),
                    ..binding(
                        1,
                        target,
                        unsafe { buffer.as_mut_ptr().add(1) }.cast(),
                        capacity,
                        indicators.as_mut_ptr(),
                    )
                };
                assert_eq!(
                    unsafe { deliver_bound(&b, 1, 0, &ColumnValues::Null, TextOutput::UTF8) },
                    RowOutcome::Success
                );
                assert_eq!(buffer, [0x7E; 66]);
                assert_eq!(indicators, [-99, SQL_NULL_DATA]);
                assert_eq!(lengths, [-98; 2]);
            }
        }
    }

    /// `SQLBindCol` points both descriptor fields at one location, so a test
    /// using it cannot tell which one a delivery wrote. Bound through the
    /// descriptor API they are separate: per the ODBC "Deferred Fields" spec the
    /// returned length belongs on `SQL_DESC_OCTET_LENGTH_PTR`, and the indicator
    /// carries only NULL status. Binary has to agree with the character targets
    /// on that, which is what this pins.
    #[test]
    fn bound_binary_reports_its_length_on_octet_length_not_the_indicator() {
        let mut buf = [0u8; 4];
        let mut ind = [-99 as SqlLen; 1];
        let mut octet = [-99 as SqlLen; 1];
        let b = ColumnBinding {
            column_number: 1,
            target_type: SQL_C_BINARY,
            target_value_ptr: buf.as_mut_ptr() as SqlPointer,
            buffer_length: 4,
            strlen_or_ind_ptr: ind.as_mut_ptr(),
            octet_length_ptr: octet.as_mut_ptr(),
        };

        let value = ColumnValues::Bytes(vec![1, 2, 3, 4, 5, 6]);
        let outcome = unsafe { deliver_bound(&b, 0, 0, &value, TextOutput::UTF8) };

        assert!(matches!(
            outcome,
            RowOutcome::Info(RowIssue::StringTruncated)
        ));
        assert_eq!(octet[0], 6, "the untruncated byte count");
        assert_eq!(
            ind[0], 0,
            "the indicator is only cleared of a stale NULL, never given the length"
        );
        assert_eq!(buf, [1, 2, 3, 4]);
    }

    /// A bound column gets one shot at a fixed buffer, so an over-long value is
    /// truncated and reported rather than chunked the way SQLGetData does it.
    #[test]
    fn character_data_is_truncated_to_the_bound_buffer() {
        let mut buf = [0u8; 8];
        let mut ind = [0 as SqlLen; 1];
        let b = binding(
            1,
            SQL_C_CHAR,
            buf.as_mut_ptr() as SqlPointer,
            8,
            ind.as_mut_ptr(),
        );
        let value = ColumnValues::String(SqlString::from_utf8_string("1234567890".into()));
        let outcome = unsafe { deliver_bound(&b, 0, 0, &value, TextOutput::UTF8) };
        assert!(matches!(
            outcome,
            RowOutcome::Info(RowIssue::StringTruncated)
        ));
        // The indicator reports the untruncated length.
        assert_eq!(ind[0], 10);
        assert_eq!(&buf[..7], b"1234567");
        assert_eq!(buf[7], 0, "the buffer stays NUL-terminated");
    }

    /// The bound-PLP indicator rule, pinned in process. Every case here was
    /// first observed on msodbcsql; the e2e suite proves the wiring, this
    /// proves the decision without needing a live server.
    #[test]
    fn plp_indicator_matches_msodbcsql() {
        // Everything arrived: the produced length is exact, whether or not the
        // bytes were transcoded on the way.
        assert_eq!(plp_indicator(10, false, true, Some(20)), 10);
        assert_eq!(plp_indicator(10, false, false, Some(10)), 10);

        // Truncated, and the delivered unit matches the wire's: the full length
        // is knowable, so it is reported.
        assert_eq!(plp_indicator(30, true, false, Some(5000)), 5000);
        assert_eq!(plp_indicator(30, true, false, Some(10000)), 10000);

        // Truncated while transcoding: wire bytes are the wrong unit and the
        // produced count is not the total, so neither can be reported.
        assert_eq!(plp_indicator(31, true, true, Some(10000)), SQL_NO_TOTAL);

        // A streamed value of unknown length has no total to report either.
        assert_eq!(plp_indicator(31, true, false, None), SQL_NO_TOTAL);
    }

    #[test]
    fn utf8_truncation_drops_a_partial_character() {
        for mut bytes in [
            b"abc\xc3".to_vec(),
            b"abc\xe4\xbd".to_vec(),
            b"abc\xf0\x9f\x98".to_vec(),
        ] {
            trim_partial_utf8(&mut bytes);
            assert_eq!(bytes, b"abc");
        }

        let mut complete = "abc\u{1f600}".as_bytes().to_vec();
        trim_partial_utf8(&mut complete);
        assert_eq!(complete, "abc\u{1f600}".as_bytes());
    }

    /// A zero-length character binding is a length probe, as it is for
    /// SQLGetData: report what is available, write nothing, flag truncation.
    #[test]
    fn a_zero_length_character_binding_probes_the_length() {
        let mut buf = [b'#'; 4];
        let mut ind = [-999 as SqlLen; 1];
        let b = binding(
            1,
            SQL_C_CHAR,
            buf.as_mut_ptr() as SqlPointer,
            0,
            ind.as_mut_ptr(),
        );

        let value = ColumnValues::String(SqlString::new(b"hello".to_vec(), EncodingType::Utf8));
        let outcome = unsafe { deliver_bound(&b, 0, 0, &value, TextOutput::UTF8) };

        assert!(matches!(
            outcome,
            RowOutcome::Info(RowIssue::StringTruncated)
        ));
        assert_eq!(ind[0], 5, "the available length is reported");
        assert_eq!(buf, [b'#'; 4], "a zero-length buffer is never written");
    }

    /// A drained cursor is not an error: the result set ended on an earlier
    /// fetch and the cursor stays open until it is explicitly closed. The rowset
    /// counters still have to be written so the caller sees zero rows.
    #[test]
    fn fetch_after_the_cursor_drained_reports_an_empty_rowset() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        let mut rows_fetched: SqlULen = 999;
        let mut status = [SQL_ROW_SUCCESS; 3];
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            set_rows_fetched_ptr(&h, &mut rows_fetched);
            set_row_status_ptr(&h, status.as_mut_ptr());
            s.column_metadata = int_columns(1);
        }
        set_row_array_size(&h, 3);
        // active_stmt stays None: an earlier fetch drained the connection.
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_NO_DATA);
        assert_eq!(rows_fetched, 0);
        assert_eq!(status, [SQL_ROW_NOROW; 3]);
    }

    /// The connection can only serve one statement's results at a time.
    #[test]
    fn fetch_while_another_statement_owns_the_connection_is_rejected() {
        let mut h = TestHandles::with_env_dbc_stmt();
        let other_stmt = h.alloc_extra_stmt();
        open_cursor(&h);
        {
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let mut d = dbc.inner.lock().unwrap();
            d.wire.set_owner_for_test(Some(other_stmt));
        }
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        assert_last_diag(&s.diag_records, ERR_CONNECTION_BUSY);
    }

    /// AB#49225: while a concurrent call on the same statement has the client
    /// checked out, a fetch is busy, not missing its client.
    #[test]
    fn fetch_while_the_statement_has_the_client_checked_out_is_busy() {
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let lease =
            crate::test_support::lease_for_test(dbc, h.stmt, tds_client_from_tokens(Vec::new()));

        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_CONNECTION_BUSY,
        );
        dbc.return_lease(lease, LeaseReturn::Release);
    }

    /// A statement positioned on a no-row result (DDL / DML / PRINT) has no
    /// columns to fetch, which is 24000 rather than an empty rowset.
    #[test]
    fn fetch_on_a_no_column_result_is_a_cursor_state_error() {
        let h = TestHandles::with_env_dbc_stmt();
        open_cursor(&h);
        {
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let mut d = dbc.inner.lock().unwrap();
            d.wire.set_owner_for_test(Some(h.stmt));
        }
        let rc = unsafe { sql_fetch_scroll(h.stmt, SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = stmt.inner.lock().unwrap();
        // No TDS client is attached either, so the no-client guard fires first;
        // both are cursor-state failures rather than a silent empty rowset.
        assert!(matches!(
            s.diag_records.last().unwrap().sql_state,
            SQLSTATE_HY000 | SQLSTATE_24000
        ));
    }

    /// The exported entry point is what the Driver Manager calls, so it needs
    /// its own guard against a null handle.
    #[test]
    fn the_exported_entry_point_rejects_a_null_handle() {
        let rc =
            unsafe { crate::api::exports::SQLFetchScroll(std::ptr::null_mut(), SQL_FETCH_NEXT, 0) };
        assert_eq!(rc, SQL_INVALID_HANDLE);
    }

    /// ODBC ignores BufferLength for a fixed-width target, so the stride has to
    /// come from the C type. Honouring a bogus length would place later rows
    /// outside the application's array.
    #[test]
    fn fixed_width_stride_ignores_the_buffer_length() {
        // A caller that passes the whole array size rather than one element.
        assert_eq!(element_stride(SQL_C_SLONG, 400), 4);
        assert_eq!(element_stride(SQL_C_SBIGINT, 1), 8);
        assert_eq!(element_stride(SQL_C_TYPE_TIMESTAMP, 999), 16);
        // Character and binary targets are sized by the application.
        assert_eq!(element_stride(SQL_C_CHAR, 32), 32);
        assert_eq!(element_stride(SQL_C_WCHAR, 64), 64);
        // A negative length cannot become a huge stride.
        assert_eq!(element_stride(SQL_C_CHAR, -8), 0);
    }

    #[test]
    fn typed_plp_materialization_is_bounded_for_known_and_streamed_lengths() {
        assert!(typed_plp_chunk_fits(
            0,
            PLP_TYPED_MATERIALIZE_LIMIT,
            Some(PLP_TYPED_MATERIALIZE_LIMIT as u64)
        ));
        assert!(!typed_plp_chunk_fits(
            0,
            1,
            Some(PLP_TYPED_MATERIALIZE_LIMIT as u64 + 1)
        ));
        assert!(!typed_plp_chunk_fits(PLP_TYPED_MATERIALIZE_LIMIT, 1, None));
        assert!(!typed_plp_chunk_fits(usize::MAX, 1, None));
    }

    /// NULL with nowhere to report it is 22002: leaving the slot untouched
    /// would read back as the previous row's value with no way to tell.
    #[test]
    fn null_without_an_indicator_is_an_error() {
        let mut buf = [7i32; 1];
        let b = binding(
            1,
            SQL_C_SLONG,
            buf.as_mut_ptr() as SqlPointer,
            0,
            ptr::null_mut(),
        );
        let outcome = unsafe { deliver_bound(&b, 0, 0, &ColumnValues::Null, TextOutput::UTF8) };
        assert_eq!(outcome.issue(), Some(RowIssue::IndicatorRequired));
        assert_eq!(outcome.status(), SQL_ROW_ERROR);
        assert_eq!(
            buf[0], 7,
            "the stale value is left visible, not overwritten"
        );
    }

    /// A non-NULL value still delivers without an indicator; only NULL needs one.
    #[test]
    fn a_value_without_an_indicator_still_delivers() {
        let mut buf = [0i32; 1];
        let b = binding(
            1,
            SQL_C_SLONG,
            buf.as_mut_ptr() as SqlPointer,
            0,
            ptr::null_mut(),
        );
        let outcome = unsafe { deliver_bound(&b, 0, 0, &ColumnValues::Int(42), TextOutput::UTF8) };
        assert!(matches!(outcome, RowOutcome::Success));
        assert_eq!(buf[0], 42);
    }

    /// SQL_ATTR_ROW_BIND_OFFSET_PTR displaces the data and indicator bases by
    /// the same byte count, so the application can move a whole rowset.
    #[test]
    fn the_bind_offset_displaces_both_bases() {
        let mut buf = [0i32; 4];
        let mut ind = [0 as SqlLen; 4];
        let b = binding(
            1,
            SQL_C_SLONG,
            buf.as_mut_ptr() as SqlPointer,
            0,
            ind.as_mut_ptr(),
        );
        // A whole-rowset displacement, which is what the attribute is for: a
        // byte count that leaves both arrays naturally aligned.
        let offset = std::mem::size_of::<SqlLen>();
        let outcome =
            unsafe { deliver_bound(&b, 0, offset, &ColumnValues::Int(99), TextOutput::UTF8) };
        assert!(matches!(outcome, RowOutcome::Success));
        assert_eq!(buf[0], 0, "the offset must skip past the first slots");
        assert_eq!(buf[offset / std::mem::size_of::<i32>()], 99);
        assert_eq!(ind[0], 0, "the indicator base moves too");
        assert_eq!(ind[offset / std::mem::size_of::<SqlLen>()], 4);
    }

    #[test]
    fn a_zero_offset_reads_as_zero_from_a_null_pointer() {
        assert_eq!(unsafe { read_bind_offset(ptr::null_mut()) }, 0);
        let mut value: SqlULen = 24;
        assert_eq!(unsafe { read_bind_offset(&mut value) }, 24);
    }

    /// Each conversion failure keeps its own SQLSTATE rather than being
    /// flattened into one truncation warning.
    #[test]
    fn conversion_failures_map_to_their_own_sqlstate() {
        let mut buf = [0u8; 1];
        let mut ind = [0 as SqlLen; 1];
        // A bigint that cannot fit a tinyint target is 22003.
        let b = binding(
            1,
            SQL_C_TINYINT,
            buf.as_mut_ptr() as SqlPointer,
            0,
            ind.as_mut_ptr(),
        );
        let outcome =
            unsafe { deliver_bound(&b, 0, 0, &ColumnValues::BigInt(i64::MAX), TextOutput::UTF8) };
        assert_eq!(outcome.issue(), Some(RowIssue::OutOfRange));

        // A target this driver does not deliver is HYC00, not a truncation.
        let mut bin = [0u8; 8];
        let unsupported = binding(
            1,
            SQL_C_BINARY,
            bin.as_mut_ptr() as SqlPointer,
            8,
            ind.as_mut_ptr(),
        );
        let outcome =
            unsafe { deliver_bound(&unsupported, 0, 0, &ColumnValues::Int(1), TextOutput::UTF8) };
        assert_eq!(outcome.issue(), Some(RowIssue::Unsupported));
    }

    /// Each issue posts the SQLSTATE the same value would have produced through
    /// SQLGetData.
    #[test]
    fn each_issue_posts_its_own_sqlstate() {
        let cases: &[(RowIssue, [u8; 5])] = &[
            (RowIssue::StringTruncated, *b"01004"),
            (RowIssue::FractionalTruncated, *b"01S07"),
            (RowIssue::OutOfRange, *b"22003"),
            (RowIssue::InvalidDatetimeFormat, *b"22007"),
            (RowIssue::DatetimeFieldOverflow, *b"22008"),
            (RowIssue::Restricted, *b"07006"),
            (RowIssue::InvalidCharacter, *b"22018"),
            (RowIssue::IndicatorRequired, *b"22002"),
            (RowIssue::Unsupported, *b"HYC00"),
            (RowIssue::Internal, *b"HY000"),
        ];
        for (issue, state) in cases {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt.inner.lock().unwrap();
            issue.post(&mut s);
            assert_eq!(
                s.diag_records.last().unwrap().sql_state,
                *state,
                "{issue:?}"
            );
        }
    }

    #[test]
    fn internal_typed_conversion_failure_is_a_row_error() {
        assert_eq!(
            typed_conv_outcome(Err(ConvError::Internal)),
            RowOutcome::Error(RowIssue::Internal)
        );
    }

    /// The rows the fetch did not fill must be marked, or the application reads
    /// stale statuses from a previous, longer rowset.
    #[test]
    fn unfilled_rows_are_marked_norow() {
        let mut status = [SQL_ROW_SUCCESS; 5];
        mark_no_rows(status.as_mut_ptr(), 2, 5);
        assert_eq!(
            status,
            [
                SQL_ROW_SUCCESS,
                SQL_ROW_SUCCESS,
                SQL_ROW_NOROW,
                SQL_ROW_NOROW,
                SQL_ROW_NOROW
            ]
        );
    }

    #[test]
    fn row_status_and_outcome_merge_keeps_the_worst() {
        let info = RowOutcome::Info(RowIssue::StringTruncated);
        let err = RowOutcome::Error(RowIssue::OutOfRange);
        assert_eq!(RowOutcome::Success.status(), SQL_ROW_SUCCESS);
        assert_eq!(info.status(), SQL_ROW_SUCCESS_WITH_INFO);
        assert_eq!(err.status(), SQL_ROW_ERROR);
        assert!(matches!(
            RowOutcome::Success.merge(info),
            RowOutcome::Info(_)
        ));
        assert!(matches!(info.merge(err), RowOutcome::Error(_)));
        assert!(matches!(
            err.merge(RowOutcome::Success),
            RowOutcome::Error(_)
        ));
        // An issue survives being merged with a clean row from either side.
        assert!(matches!(
            info.merge(RowOutcome::Success),
            RowOutcome::Info(_)
        ));
        assert!(matches!(
            RowOutcome::Success.merge(RowOutcome::Success),
            RowOutcome::Success
        ));
        // The reason survives the merge so the statement can report it.
        assert_eq!(info.merge(err).issue(), Some(RowIssue::OutOfRange));
        assert_eq!(RowOutcome::Success.issue(), None);
    }
}
