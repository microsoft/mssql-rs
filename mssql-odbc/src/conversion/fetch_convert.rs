// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared fetch conversion core: `ColumnValues` → a requested `SQL_C_*` target
//! buffer.
//!
//! This is the value-level conversion used by both `SQLGetData` (row-by-row)
//! and, later, `SQLBindCol` block fetch (P3). It is deliberately free of any
//! statement-handle or diagnostic-list coupling: it writes the converted value
//! into the caller's buffer and reports success/failure through [`ConvError`],
//! leaving the SQLSTATE posting to the caller (whose diagnostic target differs
//! between the two fetch paths).
//!
//! Scope: the fixed-width integer C targets, floating-point targets
//! (`SQL_C_FLOAT` / `SQL_C_DOUBLE`), `SQL_C_GUID`, and the date/time C structs
//! (`SQL_C_TYPE_DATE` / `TIME` / `TIMESTAMP`, `SQL_C_SS_TIME2`,
//! `SQL_C_SS_TIMESTAMPOFFSET`), plus an ISO-style text formatter for date/time
//! character output. Unhandled source/target pairs return
//! [`ConvError::NotHandledHere`] so callers can fall back to their existing paths
//! (e.g. the character conversion in `get_data`).

use std::fmt::Write as _;
use std::ops::ControlFlow;

use crate::api::odbc_types::{
    SQL_C_BIT, SQL_C_DATE, SQL_C_DOUBLE, SQL_C_FLOAT, SQL_C_GUID, SQL_C_LONG, SQL_C_SBIGINT,
    SQL_C_SHORT, SQL_C_SLONG, SQL_C_SS_TIME2, SQL_C_SS_TIMESTAMPOFFSET, SQL_C_SSHORT,
    SQL_C_STINYINT, SQL_C_TIME, SQL_C_TIMESTAMP, SQL_C_TINYINT, SQL_C_TYPE_DATE, SQL_C_TYPE_TIME,
    SQL_C_TYPE_TIMESTAMP, SQL_C_UBIGINT, SQL_C_ULONG, SQL_C_USHORT, SQL_C_UTINYINT, SqlDateStruct,
    SqlGuid, SqlLen, SqlPointer, SqlSmallInt, SqlSsTime2Struct, SqlSsTimestampoffsetStruct,
    SqlTimeStruct, SqlTimestampStruct,
};
use crate::api::type_rules::is_integer_c_type;
use crate::api::util::{StackText, write_if_some};
use crate::conversion::datetime::{
    DAYS_0001_TO_1900, DateTimeParts, MAX_DAYS_SINCE_0001, TICKS_PER_DAY,
    civil_from_days_since_0001, current_local_date, hms_from_ticks_100ns, parse_datetime_literal,
};
use crate::conversion::error::{ConvError, ConvOk};
use crate::conversion::numeric::{
    NumericSource, narrow_f64_to_f32, narrow_i128, parse_numeric_text,
};
use mssql_tds::datatypes::column_values::{
    ColumnValues, SqlDate, SqlDateTime2, SqlDateTimeOffset, SqlTime,
};

use super::client_encoding::{ClientEncoding, ClientText};

#[derive(Clone, Copy, Debug)]
pub(crate) struct TextOutput {
    pub(crate) encoding: ClientEncoding,
    pub(crate) warn_on_loss: bool,
}

impl TextOutput {
    pub(crate) const UTF8: Self = Self {
        encoding: ClientEncoding::UTF8,
        warn_on_loss: false,
    };

    pub(crate) fn can_copy_utf8(self, bytes: &[u8]) -> bool {
        self.encoding.is_utf8() || (self.encoding.is_ascii_compatible() && bytes.is_ascii())
    }

    /// Counts loss only where encoded characters overlap the delivered byte range.
    pub(crate) fn range_has_loss(
        self,
        text: &str,
        offset: usize,
        length: usize,
    ) -> Result<bool, ConvError> {
        self.text_range_has_loss(ClientText::Str(text), offset, length)
    }

    /// [`Self::range_has_loss`] over text that may still be in its wire
    /// encoding, each character encoded on its own.
    pub(crate) fn text_range_has_loss(
        self,
        text: ClientText<'_>,
        offset: usize,
        length: usize,
    ) -> Result<bool, ConvError> {
        if length == 0 {
            return Ok(false);
        }
        let end = offset.saturating_add(length);
        let mut written = 0_usize;
        let found = text.try_for_each_char(|ch| {
            let (encoded, had_loss) = self.encoding.measure_char(ch)?;
            let next = written.saturating_add(encoded);
            if next > offset && written < end && had_loss {
                return Ok(ControlFlow::Break(true));
            }
            written = next;
            Ok(if written >= end {
                ControlFlow::Break(false)
            } else {
                ControlFlow::Continue(())
            })
        })?;
        Ok(found == ControlFlow::Break(true))
    }
}

/// Returns `true` if `target_type` is one of the fixed-width integer C types
/// handled by [`convert_integer_c`]. Lets a caller decide whether to route a
/// request here before it has a value in hand.
///
/// Wider than [`is_integer_c_type`]: `convert_integer_c` also serves `SQL_C_BIT`,
/// which is a routing decision rather than a claim that a bit is an integer.
pub(crate) fn is_integer_c_target(target_type: SqlSmallInt) -> bool {
    is_integer_c_type(target_type) || target_type == SQL_C_BIT
}

/// Writes a `Copy` value of type `T` to `ptr` (when non-null) and sets the
/// indicator to `size_of::<T>()`.
///
/// # Safety
/// `ptr`, when non-null, must be valid for a write of `size_of::<T>()` bytes.
/// The write is unaligned-safe. `ind` follows the same contract as
/// [`write_if_some`].
unsafe fn write_fixed<T: Copy>(ptr: SqlPointer, value: T, ind: *mut SqlLen) -> ConvOk {
    if !ptr.is_null() {
        unsafe { (ptr as *mut T).write_unaligned(value) };
    }
    unsafe { write_if_some(ind, std::mem::size_of::<T>() as SqlLen) };
    ConvOk::Exact
}

/// The `money` / `smallmoney` wire value as an integer scaled by 10^4.
pub(crate) fn money_scaled(lsb: i32, msb: i32) -> i64 {
    (i64::from(lsb) & 0xFFFF_FFFF) | (i64::from(msb) << 32)
}

/// Interprets a column as a number.
///
/// [`ConvError::Restricted`] (`07006`) means the column type has no numeric
/// interpretation at all; [`ConvError::OutOfRange`] (`22003`) means the column
/// is numeric but the value cannot be represented here.
fn numeric_source(value: &ColumnValues) -> Result<NumericSource, ConvError> {
    match value {
        ColumnValues::TinyInt(x) => Ok(NumericSource::Int(i128::from(*x))),
        ColumnValues::SmallInt(x) => Ok(NumericSource::Int(i128::from(*x))),
        ColumnValues::Int(x) => Ok(NumericSource::Int(i128::from(*x))),
        ColumnValues::BigInt(x) => Ok(NumericSource::Int(i128::from(*x))),
        ColumnValues::Bit(b) => Ok(NumericSource::Int(i128::from(*b))),
        ColumnValues::Real(x) => Ok(NumericSource::Float(f64::from(*x))),
        ColumnValues::Float(x) => Ok(NumericSource::Float(*x)),
        // `DecimalParts` stores a 128-bit magnitude. A legal 38-digit value fits
        // in `i128`, so it keeps its exact scaled form. A non-conforming server
        // can still send a magnitude above `i128::MAX`; that has no exact form
        // here but is a real number, so it degrades to the `f64` reading rather
        // than an error.
        //
        // Matches msodbcsql: `sqlccnvt.cpp` `ConvertToFixed` returns `CVT_PREC`
        // (`IDS_22_003`) for an out-of-range numeric and reserves `CVT_ILLEGAL`
        // (`IDS_07_006`) for a source with no numeric reading, and
        // `ConvertToFloat` accumulates all four words into a double. Four words
        // is also all `SQL_NUMERIC_STRUCT` can hold, and is exactly what the
        // magnitude is, so there is no wider case to diverge on.
        ColumnValues::Decimal(d) | ColumnValues::Numeric(d) => {
            let scale = u32::from(d.scale);
            Ok(match i128::try_from(d.magnitude()) {
                Ok(m) => NumericSource::Scaled {
                    mantissa: if d.is_positive { m } else { -m },
                    scale,
                },
                Err(_) => {
                    let v = d.magnitude() as f64 / 10f64.powi(scale as i32);
                    NumericSource::Float(if d.is_positive { v } else { -v })
                }
            })
        }
        ColumnValues::Money(m) => Ok(NumericSource::Scaled {
            mantissa: i128::from(money_scaled(m.lsb_part, m.msb_part)),
            scale: 4,
        }),
        ColumnValues::SmallMoney(m) => Ok(NumericSource::Scaled {
            mantissa: i128::from(m.int_val),
            scale: 4,
        }),
        // Character columns are handled by `numeric_source_or_parse`, which can
        // distinguish bad text (22018) from a non-numeric column (07006).
        _ => Err(ConvError::Restricted),
    }
}

/// Interprets a column as a number, including character columns holding a
/// numeric literal. `Err` distinguishes "not a numeric column" (`07006`) from
/// text that is not a number (`22018`) and digits that overflow (`22003`).
fn numeric_source_or_parse(value: &ColumnValues) -> Result<NumericSource, ConvError> {
    if let ColumnValues::String(s) = value {
        let text = s.to_utf8_string();
        return parse_numeric_text(&text);
    }
    numeric_source(value)
}

/// Converts a numeric column value to a fixed-width integer C target,
/// range-checking against the target type.
///
/// Accepts the integer columns, the exact-decimal columns (`decimal`,
/// `numeric`, `money`, `smallmoney`), the floating-point columns, and character
/// columns holding a numeric literal. A dropped fractional part is reported as
/// [`ConvOk::Truncated`], text that is not a valid number as
/// [`ConvError::InvalidCharacterValue`], a numeric value too wide to represent
/// as [`ConvError::OutOfRange`], and a column with no numeric interpretation as
/// [`ConvError::Restricted`].
///
/// Returns [`ConvError::NotHandledHere`] when the target is not a fixed-width
/// integer C type, letting the caller fall back to another conversion path.
///
/// # Safety
/// `target_value_ptr`, when non-null, must be valid for a write of the target
/// C type's size, and `strlen_or_ind_ptr` must be null or valid for a
/// `SqlLen` write.
pub(crate) unsafe fn convert_integer_c(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    strlen_or_ind_ptr: *mut SqlLen,
) -> Result<ConvOk, ConvError> {
    // Reject an unhandled target before interpreting the value, so the caller
    // can still route elsewhere.
    if !is_integer_c_target(target_type) {
        return Err(ConvError::NotHandledHere);
    }
    let source = numeric_source_or_parse(value)?;
    let (v, truncated) = source.to_i128_truncating().ok_or(ConvError::OutOfRange)?;

    macro_rules! narrow {
        ($ty:ty) => {{ narrow_i128::<$ty>(v)? }};
    }

    match target_type {
        // One byte either way - signedness only decides the range check, not the
        // storage. A `tinyint` source is already a byte, so there is nothing to
        // check and it copies through, which is how a value above 127 survives.
        // Any other source has to be narrowed to fit, and that narrowing is
        // signed: -128..127.
        //
        // msodbcsql draws the same line. sqlext.h leaves the choice open
        // (SQL_C_TINYINT carries neither sign offset); ConvertToFixed then skips
        // its SCHAR range check when either side is a tinyint flavour, and
        // sqlcdata.cpp bypasses the converter entirely for a `tinyint` column.
        // SQL_C_STINYINT gets no such exemption, which is why 200 into it below
        // is still 22003.
        SQL_C_TINYINT => match value {
            ColumnValues::TinyInt(b) => unsafe {
                write_fixed(target_value_ptr, *b, strlen_or_ind_ptr)
            },
            _ => unsafe { write_fixed(target_value_ptr, narrow!(i8), strlen_or_ind_ptr) },
        },
        SQL_C_STINYINT => unsafe { write_fixed(target_value_ptr, narrow!(i8), strlen_or_ind_ptr) },
        SQL_C_UTINYINT => unsafe { write_fixed(target_value_ptr, narrow!(u8), strlen_or_ind_ptr) },
        SQL_C_SSHORT | SQL_C_SHORT => unsafe {
            write_fixed(target_value_ptr, narrow!(i16), strlen_or_ind_ptr)
        },
        SQL_C_USHORT => unsafe { write_fixed(target_value_ptr, narrow!(u16), strlen_or_ind_ptr) },
        SQL_C_SLONG | SQL_C_LONG => unsafe {
            write_fixed(target_value_ptr, narrow!(i32), strlen_or_ind_ptr)
        },
        SQL_C_ULONG => unsafe { write_fixed(target_value_ptr, narrow!(u32), strlen_or_ind_ptr) },
        SQL_C_SBIGINT => unsafe { write_fixed(target_value_ptr, narrow!(i64), strlen_or_ind_ptr) },
        SQL_C_UBIGINT => unsafe { write_fixed(target_value_ptr, narrow!(u64), strlen_or_ind_ptr) },
        // A bit target only accepts 0 or 1; any other value is out of range.
        SQL_C_BIT => {
            // msodbcsql treats a negative value as out of range for BIT even when
            // it truncates to zero (sqlccnvt.cpp: `!fUnsignedIn && CVT_FRACT_TRUNC
            // && SQL_C_BIT` -> CVT_PREC, and `dTemp < 0 && SQL_C_BIT` -> CVT_PREC).
            if source.is_negative() {
                return Err(ConvError::OutOfRange);
            }
            let b: u8 = match v {
                0 => 0,
                1 => 1,
                _ => return Err(ConvError::OutOfRange),
            };
            unsafe { write_fixed(target_value_ptr, b, strlen_or_ind_ptr) }
        }
        // Unreachable: the `is_integer_c_target` gate above already rejected any
        // other target. Kept as a backstop if the gate and this match diverge.
        _ => return Err(ConvError::NotHandledHere),
    };
    Ok(if truncated {
        ConvOk::Truncated
    } else {
        ConvOk::Exact
    })
}

/// Returns `true` if `target_type` is one of the floating-point C types handled
/// by [`convert_float_c`].
pub(crate) fn is_float_c_target(target_type: SqlSmallInt) -> bool {
    matches!(target_type, SQL_C_FLOAT | SQL_C_DOUBLE)
}

/// Converts a numeric column value to a floating-point C target.
///
/// Returns [`ConvError::NotHandledHere`] only when the target is not a
/// floating-point C type. A column with no numeric interpretation is
/// [`ConvError::Restricted`], a numeric value too wide to represent is
/// [`ConvError::OutOfRange`], and text that is not a valid number is
/// [`ConvError::InvalidCharacterValue`].
///
/// # Safety
/// Same pointer contract as [`convert_integer_c`].
pub(crate) unsafe fn convert_float_c(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    strlen_or_ind_ptr: *mut SqlLen,
) -> Result<ConvOk, ConvError> {
    if !is_float_c_target(target_type) {
        return Err(ConvError::NotHandledHere);
    }
    let v = numeric_source_or_parse(value)?.as_f64();
    let ret = match target_type {
        // SQL_C_FLOAT is 32-bit. A `real` column is already that width, so it is
        // copied rather than range-checked, matching the exact-write path in
        // `try_write_exact_buffered_scalar` that normally serves this pairing.
        SQL_C_FLOAT => {
            let narrowed = match value {
                ColumnValues::Real(x) => *x,
                _ => narrow_f64_to_f32(v)?,
            };
            unsafe { write_fixed(target_value_ptr, narrowed, strlen_or_ind_ptr) }
        }
        SQL_C_DOUBLE => unsafe { write_fixed(target_value_ptr, v, strlen_or_ind_ptr) },
        _ => return Err(ConvError::NotHandledHere),
    };
    Ok(ret)
}

/// Converts a `uniqueidentifier` column to a `SQL_C_GUID` (`SQLGUID`) target.
///
/// # Safety
/// Same pointer contract as [`convert_integer_c`].
pub(crate) unsafe fn convert_guid_c(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    strlen_or_ind_ptr: *mut SqlLen,
) -> Result<ConvOk, ConvError> {
    if target_type != SQL_C_GUID {
        return Err(ConvError::NotHandledHere);
    }
    // The target is SQL_C_GUID but the column is not a uniqueidentifier: an
    // illegal cast rather than a gap in this converter.
    let ColumnValues::Uuid(u) = value else {
        return Err(ConvError::Restricted);
    };
    // `Uuid::as_fields` yields the GUID components in the same host-order layout
    // as `SQLGUID` (data1/data2/data3 native-endian, data4 as raw bytes).
    let (data1, data2, data3, data4) = u.as_fields();
    let guid = SqlGuid {
        data1,
        data2,
        data3,
        data4: *data4,
    };
    Ok(unsafe { write_fixed(target_value_ptr, guid, strlen_or_ind_ptr) })
}

/// Converts a TDS `date` into normalized calendar fields.
pub(crate) fn date_parts(date: &SqlDate) -> Result<DateTimeParts, ConvError> {
    checked_date_parts(i64::from(date.get_days()))
}

fn validate_date_days(days: i64) -> Result<(), ConvError> {
    if !(0..=MAX_DAYS_SINCE_0001).contains(&days) {
        return Err(ConvError::InvalidDatetimeFormat);
    }
    Ok(())
}

fn checked_date_parts(days: i64) -> Result<DateTimeParts, ConvError> {
    validate_date_days(days)?;
    let date = civil_from_days_since_0001(days);
    Ok(DateTimeParts {
        year: date.year,
        month: date.month,
        day: date.day,
        has_date: true,
        ..Default::default()
    })
}

fn validate_time_fields(time: &SqlTime) -> Result<(), ConvError> {
    if time.scale > 7 || time.time_nanoseconds >= TICKS_PER_DAY.unsigned_abs() {
        return Err(ConvError::InvalidDatetimeFormat);
    }
    Ok(())
}

/// Converts a TDS `time` into normalized clock fields.
pub(crate) fn time_parts(time: &SqlTime) -> Result<DateTimeParts, ConvError> {
    validate_time_fields(time)?;
    let t = hms_from_ticks_100ns(time.time_nanoseconds);
    Ok(DateTimeParts {
        hour: t.hour,
        minute: t.minute,
        second: t.second,
        fraction_ns: t.fraction_ns,
        scale: time.scale,
        has_time: true,
        ..Default::default()
    })
}

/// Converts a TDS `datetime2` into normalized calendar and clock fields.
pub(crate) fn datetime2_parts(datetime: &SqlDateTime2) -> Result<DateTimeParts, ConvError> {
    let date = checked_date_parts(i64::from(datetime.days))?;
    let mut parts = time_parts(&datetime.time)?;
    parts.year = date.year;
    parts.month = date.month;
    parts.day = date.day;
    parts.has_date = true;
    Ok(parts)
}

/// Converts a UTC TDS `datetimeoffset` value to its represented local time.
///
/// Rejects offset arithmetic that leaves the representable date range.
pub(crate) fn datetimeoffset_parts(
    datetime: &SqlDateTimeOffset,
) -> Result<DateTimeParts, ConvError> {
    validate_date_days(i64::from(datetime.datetime2.days))?;
    validate_time_fields(&datetime.datetime2.time)?;
    if !(-840..=840).contains(&datetime.offset) {
        return Err(ConvError::InvalidDatetimeFormat);
    }
    // The validation above makes these overflow errors unreachable. Keep checked
    // arithmetic as a defensive backstop, mapped to CVT_DT_OVERFLOW / 22008
    // rather than invalid decoded fields / 22007 (sqlcprot.h; clntcomn.cpp).
    let utc_ticks = i64::try_from(datetime.datetime2.time.time_nanoseconds)
        .map_err(|_| ConvError::DatetimeFieldOverflow)?
        .checked_add(i64::from(datetime.offset) * 60 * 10_000_000)
        .ok_or(ConvError::DatetimeFieldOverflow)?;
    let days = i64::from(datetime.datetime2.days) + utc_ticks.div_euclid(TICKS_PER_DAY);
    let date = checked_date_parts(days)?;
    let t = hms_from_ticks_100ns(
        u64::try_from(utc_ticks.rem_euclid(TICKS_PER_DAY))
            .map_err(|_| ConvError::DatetimeFieldOverflow)?,
    );
    Ok(DateTimeParts {
        year: date.year,
        month: date.month,
        day: date.day,
        hour: t.hour,
        minute: t.minute,
        second: t.second,
        fraction_ns: t.fraction_ns,
        scale: datetime.datetime2.time.scale,
        tz_hour: datetime.offset / 60,
        tz_minute: datetime.offset % 60,
        has_date: true,
        has_time: true,
        has_tz: true,
    })
}

/// Distinguishes an unrepresentable temporal value from a non-temporal source.
pub(crate) fn extract_datetime_parts(value: &ColumnValues) -> Result<DateTimeParts, ConvError> {
    let mut p = DateTimeParts::default();
    match value {
        ColumnValues::Date(date) => return date_parts(date),
        ColumnValues::Time(time) => return time_parts(time),
        ColumnValues::DateTime2(datetime) => return datetime2_parts(datetime),
        ColumnValues::DateTimeOffset(datetime) => return datetimeoffset_parts(datetime),
        ColumnValues::DateTime(dt) => {
            let date = checked_date_parts(i64::from(dt.days) + DAYS_0001_TO_1900)?;
            if date.year < 1753 || dt.time >= 24 * 60 * 60 * 300 {
                return Err(ConvError::InvalidDatetimeFormat);
            }
            // `datetime` time is counted in 1/300-second ticks since midnight.
            let ticks = u64::from(dt.time);
            let secs = ticks / 300;
            // ODBC exposes the legacy type rounded to millisecond precision.
            let fraction_ms = ((dt.time % 300) * 1_000 + 150) / 300;
            p.year = date.year;
            p.month = date.month;
            p.day = date.day;
            p.hour = (secs / 3600) as u16;
            p.minute = ((secs % 3600) / 60) as u16;
            p.second = (secs % 60) as u16;
            p.fraction_ns = fraction_ms * 1_000_000;
            // `datetime` always renders 3 fractional digits.
            p.scale = 3;
            p.has_date = true;
            p.has_time = true;
        }
        ColumnValues::SmallDateTime(dt) => {
            let date = checked_date_parts(i64::from(dt.days) + DAYS_0001_TO_1900)?;
            if dt.time >= 24 * 60 {
                return Err(ConvError::InvalidDatetimeFormat);
            }
            p.year = date.year;
            p.month = date.month;
            p.day = date.day;
            p.hour = dt.time / 60;
            p.minute = dt.time % 60;
            p.has_date = true;
            p.has_time = true;
        }
        _ => return Err(ConvError::Restricted),
    }
    Ok(p)
}

/// Returns `true` if `target_type` is one of the date/time C struct targets
/// handled by [`convert_datetime_c`].
pub(crate) fn is_datetime_c_target(target_type: SqlSmallInt) -> bool {
    matches!(
        target_type,
        SQL_C_TYPE_DATE
            | SQL_C_DATE
            | SQL_C_TYPE_TIME
            | SQL_C_TIME
            | SQL_C_SS_TIME2
            | SQL_C_TYPE_TIMESTAMP
            | SQL_C_TIMESTAMP
            | SQL_C_SS_TIMESTAMPOFFSET
    )
}

/// Returns `true` if `target_type` is one of the fixed-width C targets
/// `get_data::convert_typed_c` routes: the integer, float, GUID, and date/time structs.
/// `SQLGetData` and block fetch gate their typed-conversion path on this.
pub(crate) fn is_typed_c_target(target_type: SqlSmallInt) -> bool {
    is_integer_c_target(target_type)
        || is_float_c_target(target_type)
        || target_type == SQL_C_GUID
        || is_datetime_c_target(target_type)
}

/// Converts a date/time column value, or a character column holding a date/time
/// literal, to the requested date/time C struct.
///
/// # Safety
/// Same pointer contract as [`convert_integer_c`]; `target_value_ptr` must be
/// valid for a write of the target struct's size.
pub(crate) unsafe fn convert_datetime_c(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    strlen_or_ind_ptr: *mut SqlLen,
) -> Result<ConvOk, ConvError> {
    if matches!(
        (value, target_type),
        (ColumnValues::Time(_), SQL_C_TYPE_DATE | SQL_C_DATE)
            | (
                ColumnValues::Date(_),
                SQL_C_TYPE_TIME | SQL_C_TIME | SQL_C_SS_TIME2
            )
    ) {
        return Err(ConvError::Restricted);
    }
    let from_character = matches!(value, ColumnValues::String(_));
    let p = match value {
        // A character column must hold a valid literal for the target.
        ColumnValues::String(s) => {
            parse_datetime_literal(&s.to_utf8_string()).ok_or(ConvError::InvalidCharacterValue)?
        }
        // A date/time C target for a non-temporal column is illegal.
        _ => extract_datetime_parts(value)?,
    };

    // Appendix D: a time value converted to a timestamp takes the current date.
    // Filling it in here lets the timestamp arms keep their `has_date` guard, so
    // the date-only targets below still refuse a time value.
    // Native time also widens to timestampoffset with a zero offset
    // (ConvertToDateTime's SQL_TIME2_MAPPED branch); character input is separate.
    let mut p = p;
    if p.has_time
        && !p.has_date
        && (matches!(target_type, SQL_C_TYPE_TIMESTAMP | SQL_C_TIMESTAMP)
            || matches!(
                (value, target_type),
                (ColumnValues::Time(_), SQL_C_SS_TIMESTAMPOFFSET)
            ))
    {
        let (year, month, day) = current_local_date().ok_or(ConvError::Internal)?;
        p.year = year;
        p.month = month;
        p.day = day;
        p.has_date = true;
    }

    let ret = match target_type {
        SQL_C_TYPE_DATE | SQL_C_DATE if p.has_date => {
            let written = unsafe {
                write_fixed(
                    target_value_ptr,
                    SqlDateStruct {
                        year: p.year,
                        month: p.month,
                        day: p.day,
                    },
                    strlen_or_ind_ptr,
                )
            };
            // Dropping a non-zero time component is a truncation.
            if p.has_time && ((p.hour | p.minute | p.second) != 0 || p.fraction_ns != 0) {
                ConvOk::Truncated
            } else {
                written
            }
        }
        SQL_C_TYPE_TIME | SQL_C_TIME if p.has_time => {
            let written = unsafe {
                write_fixed(
                    target_value_ptr,
                    SqlTimeStruct {
                        hour: p.hour,
                        minute: p.minute,
                        second: p.second,
                    },
                    strlen_or_ind_ptr,
                )
            };
            // SQL_TIME_STRUCT has no fractional field.
            if p.fraction_ns != 0 {
                ConvOk::Truncated
            } else {
                written
            }
        }
        SQL_C_SS_TIME2 if p.has_time => unsafe {
            write_fixed(
                target_value_ptr,
                SqlSsTime2Struct {
                    hour: p.hour,
                    minute: p.minute,
                    second: p.second,
                    fraction: p.fraction_ns,
                },
                strlen_or_ind_ptr,
            )
        },
        SQL_C_TYPE_TIMESTAMP | SQL_C_TIMESTAMP if p.has_date => unsafe {
            write_fixed(
                target_value_ptr,
                SqlTimestampStruct {
                    year: p.year,
                    month: p.month,
                    day: p.day,
                    hour: p.hour,
                    minute: p.minute,
                    second: p.second,
                    fraction: p.fraction_ns,
                },
                strlen_or_ind_ptr,
            )
        },
        SQL_C_SS_TIMESTAMPOFFSET if p.has_date => unsafe {
            write_fixed(
                target_value_ptr,
                SqlSsTimestampoffsetStruct {
                    year: p.year,
                    month: p.month,
                    day: p.day,
                    hour: p.hour,
                    minute: p.minute,
                    second: p.second,
                    fraction: p.fraction_ns,
                    timezone_hour: p.tz_hour,
                    timezone_minute: p.tz_minute,
                },
                strlen_or_ind_ptr,
            )
        },
        // Reached when the value lacks the component the target needs, such as
        // `time` into `SQL_C_TYPE_DATE`. For character input the pairing is
        // legal and it is the text that is wrong for this target, so that stays
        // 22018 rather than becoming 07006.
        _ => {
            return Err(if from_character {
                ConvError::InvalidCharacterValue
            } else {
                ConvError::Restricted
            });
        }
    };
    Ok(ret)
}

/// Formats a [`DateTimeParts`] as an ISO-8601-style string for character
/// targets. Fractional seconds are rendered in 100 ns units (SQL Server's max
/// scale of 7 digits) with trailing zeros trimmed; a zero fraction is omitted.
pub(crate) fn format_datetime_parts(p: &DateTimeParts) -> String {
    let mut s = String::new();
    // Writing into a `String` cannot fail.
    let _ = write_datetime_parts(&mut s, p);
    s
}

/// The text [`format_datetime_parts`] produces, written into `out`; a bound
/// fetch renders it into a stack buffer this way, once per row.
pub(crate) fn write_datetime_parts(
    out: &mut impl std::fmt::Write,
    p: &DateTimeParts,
) -> std::fmt::Result {
    if p.has_date {
        write!(out, "{:04}-{:02}-{:02}", p.year, p.month, p.day)?;
    }
    if p.has_time {
        if p.has_date {
            out.write_char(' ')?;
        }
        write!(out, "{:02}:{:02}:{:02}", p.hour, p.minute, p.second)?;
        // Pad to the column's declared scale so every row of a column renders
        // the same width, matching msodbcsql (which applications rely on when
        // sizing buffers from SQLDescribeCol).
        if p.scale > 0 {
            let hundred_ns = p.fraction_ns / 100;
            let mut frac = StackText::new();
            write!(frac, "{hundred_ns:07}")?;
            let frac = frac.as_str();
            out.write_char('.')?;
            out.write_str(
                frac.get(..usize::from(p.scale).min(frac.len()))
                    .unwrap_or(frac),
            )?;
        }
    }
    if p.has_tz {
        let sign = if p.tz_hour < 0 || p.tz_minute < 0 {
            '-'
        } else {
            '+'
        };
        write!(
            out,
            " {sign}{:02}:{:02}",
            p.tz_hour.unsigned_abs(),
            p.tz_minute.unsigned_abs()
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::SqlPointer;
    use mssql_tds::datatypes::sql_string::SqlString;

    fn cp1252_warning_output() -> TextOutput {
        TextOutput {
            encoding: ClientEncoding::for_code_page(1252).unwrap(),
            warn_on_loss: true,
        }
    }

    /// Loss is reported exactly when a delivered byte window overlaps a
    /// character that took the default, each character encoded alone, for
    /// text in hand or still in its wire encoding.
    #[test]
    fn range_loss_covers_only_substitutions_in_the_window() {
        let output = cp1252_warning_output();
        let text = "A✓Bé😀C✓✓";
        let mut spans = Vec::new();
        let mut total = 0;
        for ch in text.chars() {
            let alone = ch.to_string();
            let encoded = output.encoding.encode(&alone).unwrap();
            spans.push((total, total + encoded.bytes.len(), encoded.had_loss));
            total += encoded.bytes.len();
        }
        let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let sources = [
            ClientText::Str(text),
            ClientText::Encoded(&wide, mssql_tds::encoding_rs::UTF_16LE.into()),
        ];
        for offset in 0..=total + 1 {
            for length in 0..=total + 1 - offset {
                let expected = length > 0
                    && spans
                        .iter()
                        .any(|&(start, end, loss)| loss && end > offset && start < offset + length);
                assert_eq!(
                    output.range_has_loss(text, offset, length),
                    Ok(expected),
                    "{offset}+{length}"
                );
                for source in sources {
                    assert_eq!(
                        output.text_range_has_loss(source, offset, length),
                        Ok(expected),
                        "{offset}+{length}"
                    );
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn range_loss_checks_stay_off_the_heap() {
        use crate::test_support::count_allocations;

        let output = cp1252_warning_output();
        let text = "Gr\u{fc}\u{df}e \u{3042}\u{1f600} ".repeat(60);
        let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = ClientText::Encoded(&wide, mssql_tds::encoding_rs::UTF_16LE.into());
        let (results, allocations) = count_allocations(|| {
            [
                output.text_range_has_loss(encoded, 400, 300),
                output.range_has_loss(&text, 400, 300),
                output.text_range_has_loss(encoded, 0, 3),
            ]
        });
        assert_eq!(results, [Ok(true), Ok(true), Ok(false)]);
        assert_eq!(allocations, 0);
        let (offset, allocations) =
            count_allocations(|| output.encoding.utf8_offset_for_client_bytes(&text, 500));
        assert!(offset.unwrap() > 500);
        assert_eq!(allocations, 0);
    }

    mod memory_safety {
        use super::*;
        use crate::test_support::AlignedBuffer;
        use std::fmt::Debug;
        use std::mem::MaybeUninit;

        fn check_write<T: Copy + Debug + PartialEq>(
            expected: T,
            convert: impl Fn(SqlPointer, *mut SqlLen) -> Result<ConvOk, ConvError>,
        ) {
            let width = size_of::<T>();
            let mut output = AlignedBuffer([0xA5u8; 64]);
            let mut indicator = AlignedBuffer([0xA5u8; 24]);
            assert!(width < output.0.len());
            for _ in 0..2 {
                let ptr = output.0.as_mut_ptr().wrapping_add(1).cast::<T>();
                let ind = indicator.0.as_mut_ptr().wrapping_add(1).cast::<SqlLen>();
                if align_of::<T>() > 1 {
                    assert!(!ptr.is_aligned());
                }
                assert!(!ind.is_aligned());
                assert_eq!(convert(ptr.cast(), ind), Ok(ConvOk::Exact));
                // Success initializes the value and indicator, but not struct padding.
                assert_eq!(unsafe { ptr.read_unaligned() }, expected);
                assert_eq!(
                    unsafe { ind.read_unaligned() },
                    SqlLen::try_from(width).unwrap()
                );
                assert_eq!(output.0[0], 0xA5);
                assert!(output.0[1 + width..].iter().all(|&b| b == 0xA5));
                assert_eq!(indicator.0[0], 0xA5);
                assert!(
                    indicator.0[1 + size_of::<SqlLen>()..]
                        .iter()
                        .all(|&b| b == 0xA5)
                );
            }

            let mut output = MaybeUninit::<T>::uninit();
            let mut indicator = MaybeUninit::<SqlLen>::uninit();
            assert_eq!(
                convert(output.as_mut_ptr().cast(), indicator.as_mut_ptr()),
                Ok(ConvOk::Exact)
            );
            // Neither output had an initial value; the converter must only write them.
            assert_eq!(unsafe { output.assume_init() }, expected);
            assert_eq!(
                unsafe { indicator.assume_init() },
                SqlLen::try_from(width).unwrap()
            );

            let mut indicator = MaybeUninit::<SqlLen>::uninit();
            assert_eq!(
                convert(std::ptr::null_mut(), indicator.as_mut_ptr()),
                Ok(ConvOk::Exact)
            );
            assert_eq!(
                unsafe { indicator.assume_init() },
                SqlLen::try_from(width).unwrap()
            );
            let mut output = MaybeUninit::<T>::uninit();
            assert_eq!(
                convert(output.as_mut_ptr().cast(), std::ptr::null_mut()),
                Ok(ConvOk::Exact)
            );
            assert_eq!(unsafe { output.assume_init() }, expected);
        }

        #[test]
        fn integer_targets_write_only_their_own_slots() {
            macro_rules! check {
                ($ty:ty, $($target:ident),+ $(,)?) => {
                    $(
                        let expected: $ty = 7;
                        check_write(expected, |ptr, ind| unsafe {
                            convert_integer_c(&ColumnValues::Int(7), $target, ptr, ind)
                        });
                    )+
                };
            }
            check!(i8, SQL_C_TINYINT, SQL_C_STINYINT);
            check!(u8, SQL_C_UTINYINT);
            check!(i16, SQL_C_SHORT, SQL_C_SSHORT);
            check!(u16, SQL_C_USHORT);
            check!(i32, SQL_C_LONG, SQL_C_SLONG);
            check!(u32, SQL_C_ULONG);
            check!(i64, SQL_C_SBIGINT);
            check!(u64, SQL_C_UBIGINT);
            check_write(1u8, |ptr, ind| unsafe {
                convert_integer_c(&ColumnValues::Bit(true), SQL_C_BIT, ptr, ind)
            });
        }

        #[test]
        fn floating_targets_write_only_their_own_slots() {
            check_write(1.5f32, |ptr, ind| unsafe {
                convert_float_c(&ColumnValues::Real(1.5), SQL_C_FLOAT, ptr, ind)
            });
            check_write(-2.5f64, |ptr, ind| unsafe {
                convert_float_c(&ColumnValues::Float(-2.5), SQL_C_DOUBLE, ptr, ind)
            });
        }

        #[test]
        fn guid_target_writes_only_its_own_slot() {
            let expected = SqlGuid {
                data1: 0x12345678,
                data2: 0x9ABC,
                data3: 0xDEF0,
                data4: [1, 2, 3, 4, 5, 6, 7, 8],
            };
            let source = ColumnValues::Uuid(uuid::Uuid::from_fields(
                expected.data1,
                expected.data2,
                expected.data3,
                &expected.data4,
            ));
            check_write(expected, |ptr, ind| unsafe {
                convert_guid_c(&source, SQL_C_GUID, ptr, ind)
            });
        }

        #[test]
        fn temporal_targets_initialize_fields_without_reading_padding() {
            let source = ColumnValues::DateTime2(SqlDateTime2 {
                days: 0,
                time: SqlTime {
                    time_nanoseconds: 0,
                    scale: 7,
                },
            });
            for target in [SQL_C_TYPE_DATE, SQL_C_DATE] {
                check_write(
                    SqlDateStruct {
                        year: 1,
                        month: 1,
                        day: 1,
                    },
                    |ptr, ind| unsafe { convert_datetime_c(&source, target, ptr, ind) },
                );
            }
            for target in [SQL_C_TYPE_TIME, SQL_C_TIME] {
                check_write(SqlTimeStruct::default(), |ptr, ind| unsafe {
                    convert_datetime_c(&source, target, ptr, ind)
                });
            }
            check_write(SqlSsTime2Struct::default(), |ptr, ind| unsafe {
                convert_datetime_c(&source, SQL_C_SS_TIME2, ptr, ind)
            });
            for target in [SQL_C_TYPE_TIMESTAMP, SQL_C_TIMESTAMP] {
                check_write(
                    SqlTimestampStruct {
                        year: 1,
                        month: 1,
                        day: 1,
                        ..Default::default()
                    },
                    |ptr, ind| unsafe { convert_datetime_c(&source, target, ptr, ind) },
                );
            }
            check_write(
                SqlSsTimestampoffsetStruct {
                    year: 1,
                    month: 1,
                    day: 1,
                    ..Default::default()
                },
                |ptr, ind| unsafe {
                    convert_datetime_c(&source, SQL_C_SS_TIMESTAMPOFFSET, ptr, ind)
                },
            );
        }

        #[test]
        fn rejected_conversions_leave_both_buffers_untouched() {
            type Convert = unsafe fn(
                &ColumnValues,
                SqlSmallInt,
                SqlPointer,
                *mut SqlLen,
            ) -> Result<ConvOk, ConvError>;
            let cases: [(Convert, ColumnValues, SqlSmallInt, ConvError); 4] = [
                (
                    convert_integer_c,
                    ColumnValues::Int(40000),
                    SQL_C_SSHORT,
                    ConvError::OutOfRange,
                ),
                (
                    convert_float_c,
                    ColumnValues::Float(f64::MAX),
                    SQL_C_FLOAT,
                    ConvError::OutOfRange,
                ),
                (
                    convert_guid_c,
                    ColumnValues::Int(7),
                    SQL_C_GUID,
                    ConvError::Restricted,
                ),
                (
                    convert_datetime_c,
                    ColumnValues::Int(7),
                    SQL_C_TYPE_DATE,
                    ConvError::Restricted,
                ),
            ];
            for (convert, source, target, expected) in cases {
                let mut output = [0xA5u8; 64];
                let mut indicator: SqlLen = -99;
                // Both outputs are valid even though these conversions must not write.
                let result =
                    unsafe { convert(&source, target, output.as_mut_ptr().cast(), &mut indicator) };
                assert_eq!(result, Err(expected));
                assert_eq!(output, [0xA5; 64]);
                assert_eq!(indicator, -99);
            }
        }
    }

    fn conv(
        v: &ColumnValues,
        target: SqlSmallInt,
        ptr: SqlPointer,
        ind: *mut SqlLen,
    ) -> Result<ConvOk, ConvError> {
        unsafe { convert_integer_c(v, target, ptr, ind) }
    }

    #[test]
    fn int_to_slong_roundtrip() {
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ret = conv(
            &ColumnValues::Int(-123456),
            SQL_C_SLONG,
            (&mut out as *mut i32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(out, -123456);
        assert_eq!(ind, 4);
    }

    #[test]
    fn tinyint_to_utinyint() {
        let mut out: u8 = 0;
        let mut ind: SqlLen = 0;
        let ret = conv(
            &ColumnValues::TinyInt(200),
            SQL_C_UTINYINT,
            (&mut out as *mut u8).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(out, 200);
        assert_eq!(ind, 1);
    }

    #[test]
    fn bigint_to_sbigint() {
        let mut out: i64 = 0;
        let mut ind: SqlLen = 0;
        conv(
            &ColumnValues::BigInt(i64::MIN),
            SQL_C_SBIGINT,
            (&mut out as *mut i64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(out, i64::MIN);
        assert_eq!(ind, 8);
    }

    #[test]
    fn bit_true_to_bit() {
        let mut out: u8 = 0xFF;
        let mut ind: SqlLen = 0;
        conv(
            &ColumnValues::Bit(true),
            SQL_C_BIT,
            (&mut out as *mut u8).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(out, 1);
        assert_eq!(ind, 1);
    }

    #[test]
    fn int_out_of_range_for_smallint_leaves_outputs_unchanged() {
        let mut out: i16 = 42;
        let mut ind: SqlLen = -99;
        let err = conv(
            &ColumnValues::Int(40000),
            SQL_C_SSHORT,
            (&mut out as *mut i16).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
        assert_eq!(out, 42);
        assert_eq!(ind, -99);
    }

    #[test]
    fn negative_into_unsigned_is_out_of_range() {
        let mut out: u32 = 0;
        let mut ind: SqlLen = 0;
        let err = conv(
            &ColumnValues::Int(-1),
            SQL_C_ULONG,
            (&mut out as *mut u32).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
    }

    #[test]
    fn real_into_integer_target_truncates() {
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ok = conv(
            &ColumnValues::Real(1.5),
            SQL_C_SLONG,
            (&mut out as *mut i32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 1);
    }

    #[test]
    fn non_integer_target_is_unsupported() {
        let mut out: [u8; 8] = [0; 8];
        let mut ind: SqlLen = 0;
        let err = conv(
            &ColumnValues::Int(1),
            crate::api::odbc_types::SQL_C_DOUBLE,
            out.as_mut_ptr().cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::NotHandledHere);
    }

    #[test]
    fn null_target_pointer_still_sets_indicator() {
        let mut ind: SqlLen = -99;
        let ret = conv(
            &ColumnValues::Int(7),
            SQL_C_SLONG,
            std::ptr::null_mut(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(ind, 4);
    }

    #[test]
    fn bit_out_of_range_rejected() {
        let mut out: u8 = 0;
        let mut ind: SqlLen = 0;
        let err = conv(
            &ColumnValues::Int(2),
            SQL_C_BIT,
            (&mut out as *mut u8).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
    }

    fn conv_f(
        v: &ColumnValues,
        target: SqlSmallInt,
        ptr: SqlPointer,
        ind: *mut SqlLen,
    ) -> Result<ConvOk, ConvError> {
        unsafe { convert_float_c(v, target, ptr, ind) }
    }

    #[test]
    fn real_to_float_target() {
        let mut out: f32 = 0.0;
        let mut ind: SqlLen = 0;
        let ret = conv_f(
            &ColumnValues::Real(1.5),
            SQL_C_FLOAT,
            (&mut out as *mut f32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(out, 1.5);
        assert_eq!(ind, 4);
    }

    #[test]
    fn float_to_double_target() {
        let mut out: f64 = 0.0;
        let mut ind: SqlLen = 0;
        conv_f(
            &ColumnValues::Float(2.5),
            SQL_C_DOUBLE,
            (&mut out as *mut f64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(out, 2.5);
        assert_eq!(ind, 8);
    }

    #[test]
    fn int_to_double_target() {
        let mut out: f64 = 0.0;
        let mut ind: SqlLen = 0;
        conv_f(
            &ColumnValues::Int(42),
            SQL_C_DOUBLE,
            (&mut out as *mut f64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(out, 42.0);
    }

    // ---- P1a: mandatory source-type conversions --------------------------
    /// Builds a `decimal`/`numeric` column value from a literal.
    fn dec(s: &str, precision: u8, scale: u8) -> ColumnValues {
        use mssql_tds::datatypes::decoder::DecimalParts;
        ColumnValues::Numeric(DecimalParts::from_string(s, precision, scale).unwrap())
    }

    fn utf8_col(s: &str) -> ColumnValues {
        ColumnValues::String(SqlString::from_utf8_string(s.to_string()))
    }

    #[test]
    fn decimal_into_double_target() {
        let mut out: f64 = 0.0;
        let mut ind: SqlLen = 0;
        let ok = conv_f(
            &dec("12345.6789", 18, 4),
            SQL_C_DOUBLE,
            (&mut out as *mut f64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Exact);
        assert!((out - 12345.6789).abs() < 1e-9);
    }

    #[test]
    fn decimal_into_bigint_target_truncates() {
        let mut out: i64 = 0;
        let mut ind: SqlLen = 0;
        let ok = conv(
            &dec("12345.6789", 18, 4),
            SQL_C_SBIGINT,
            (&mut out as *mut i64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 12345);
    }

    #[test]
    fn money_into_double_target() {
        use mssql_tds::datatypes::column_values::SqlMoney;
        // 1234.5678 scaled by 10^4 = 12_345_678.
        let mut out: f64 = 0.0;
        let mut ind: SqlLen = 0;
        let ok = conv_f(
            &ColumnValues::Money(SqlMoney::from(12_345_678i32)),
            SQL_C_DOUBLE,
            (&mut out as *mut f64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Exact);
        assert!((out - 1234.5678).abs() < 1e-9);
    }

    #[test]
    fn smallmoney_into_integer_target_truncates() {
        use mssql_tds::datatypes::column_values::SqlSmallMoney;
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ok = conv(
            &ColumnValues::SmallMoney(SqlSmallMoney::from(12_345_678i32)),
            SQL_C_SLONG,
            (&mut out as *mut i32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 1234);
    }

    #[test]
    fn float_into_integer_target_truncates() {
        // msodbcsql18: CAST(1234.99 AS float) -> SQL_C_SLONG gives 1234 + 01S07.
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ok = conv(
            &ColumnValues::Float(1234.99),
            SQL_C_SLONG,
            (&mut out as *mut i32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 1234);
    }

    #[test]
    fn character_source_into_integer_target() {
        // msodbcsql18: CAST('123' AS varchar(10)) -> SQL_C_SLONG gives 123.
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ok = conv(
            &utf8_col("123"),
            SQL_C_SLONG,
            (&mut out as *mut i32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Exact);
        assert_eq!(out, 123);
    }

    /// Only blanks are padding, in this direction too. `Convert` routes a
    /// character source to `ConvertToFixed`'s `case SQL_C_CHAR` arm whichever
    /// way the data moves - `SQL_C_CHAR` and `SQL_CHAR` are both `1` - so
    /// `CharToBigint`'s blanks-only trim (`sqlccnvt.cpp:7777`) governs a column
    /// exactly as it governs a bound parameter. Shared with the parameter path
    /// through `parse_numeric_text`.
    #[test]
    fn only_blanks_pad_a_numeric_column() {
        for text in ["  123  ", "+123", "-123"] {
            let mut out: i32 = 0;
            let mut ind: SqlLen = 0;
            assert!(
                conv(
                    &utf8_col(text),
                    SQL_C_SLONG,
                    (&mut out as *mut i32).cast(),
                    &mut ind,
                )
                .is_ok(),
                "{text:?} should parse"
            );
        }

        // A tab, an interior blank, and a non-breaking space are not padding.
        for bad in ["\t123", "123\n", "1 23", "\u{a0}123", "1,234"] {
            let mut out: i32 = 0;
            let mut ind: SqlLen = 0;
            let err = conv(
                &utf8_col(bad),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
            .unwrap_err();
            assert_eq!(
                err,
                ConvError::InvalidCharacterValue,
                "{bad:?} was accepted"
            );
        }
    }

    /// A literal too wide for an exact `i128` mantissa reaches a float target at
    /// full precision. `parse_numeric_text` reduces it for integer targets, and
    /// routing that reduction to `as_f64` would hand `SQL_C_DOUBLE` about 1.1.
    #[test]
    fn wide_decimal_column_reaches_a_double_target() {
        let mut out: f64 = 0.0;
        let mut ind: SqlLen = 0;
        conv_f(
            &utf8_col("1.234567890123456789012345678901234567890"),
            SQL_C_DOUBLE,
            (&mut out as *mut f64).cast(),
            &mut ind,
        )
        .unwrap();
        assert!((out - 1.234_567_890_123_456_7).abs() < 1e-15, "got {out}");
        assert_eq!(ind, 8);
    }

    /// The same literal to an integer target keeps the dropped-fraction report
    /// the reduction exists for.
    #[test]
    fn wide_decimal_column_truncating_to_an_integer_reports_truncation() {
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ok = conv(
            &utf8_col("7.000000000000000000000000000000000000000001"),
            SQL_C_SLONG,
            (&mut out as *mut i32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 7);
    }

    /// `SQL_C_FLOAT` narrows to 32 bits through its own arm, so it needs the
    /// approximation too - and a wide literal past the `f32` range is `22003`
    /// there rather than infinity.
    #[test]
    fn wide_decimal_column_reaches_a_single_precision_target() {
        let mut out: f32 = 0.0;
        let mut ind: SqlLen = 0;
        conv_f(
            &utf8_col("1.234567890123456789012345678901234567890"),
            SQL_C_FLOAT,
            (&mut out as *mut f32).cast(),
            &mut ind,
        )
        .unwrap();
        assert!((out - 1.234_567_9_f32).abs() < 1e-6, "got {out}");
        assert_eq!(ind, 4);

        let mut big: f32 = 0.0;
        let err = conv_f(
            &utf8_col("400000000000000000000000000000000000000000.5"),
            SQL_C_FLOAT,
            (&mut big as *mut f32).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
    }

    /// A `real` column into `SQL_C_FLOAT` is the identity pairing, so it is
    /// copied. Routing it through the narrowing check would make a subnormal
    /// that the column already holds exactly come back as `22003`, and would
    /// disagree with `try_write_exact_buffered_scalar`, which serves this
    /// pairing on the buffered path.
    ///
    /// Measured on retail 18.6.2.1: round-tripping `1e-40` through a `real`
    /// parameter and reading it back into a `SQL_C_FLOAT` buffer returns
    /// `SQL_SUCCESS` and `9.99995e-41`.
    #[test]
    fn a_real_column_reaches_a_single_precision_target_unchecked() {
        for v in [1e-40f32, -1e-40f32, f32::MIN_POSITIVE / 2.0] {
            let mut out: f32 = 0.0;
            let mut ind: SqlLen = 0;
            conv_f(
                &ColumnValues::Real(v),
                SQL_C_FLOAT,
                (&mut out as *mut f32).cast(),
                &mut ind,
            )
            .unwrap();
            assert_eq!(out, v, "value {v:e}");
            assert_eq!(ind, 4);
        }

        // A genuine 64-bit source still meets the rule.
        let mut out: f32 = 0.0;
        let mut ind: SqlLen = 0;
        let err = conv_f(
            &ColumnValues::Float(1e-40),
            SQL_C_FLOAT,
            (&mut out as *mut f32).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
    }

    #[test]
    fn character_source_with_fraction_truncates() {
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ok = conv(
            &utf8_col(" -42.75 "),
            SQL_C_SLONG,
            (&mut out as *mut i32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, -42);
    }

    #[test]
    fn character_source_into_double_target() {
        let mut out: f64 = 0.0;
        let mut ind: SqlLen = 0;
        conv_f(
            &utf8_col("1.5e3"),
            SQL_C_DOUBLE,
            (&mut out as *mut f64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(out, 1500.0);
    }

    #[test]
    fn non_numeric_character_source_is_invalid_character_value() {
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let err = conv(
            &utf8_col("not-a-number"),
            SQL_C_SLONG,
            (&mut out as *mut i32).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::InvalidCharacterValue);
    }

    #[test]
    fn decimal_out_of_range_for_target_is_rejected() {
        let mut out: i16 = 0;
        let mut ind: SqlLen = 0;
        let err = conv(
            &dec("99999.5", 18, 1),
            SQL_C_SSHORT,
            (&mut out as *mut i16).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
    }

    #[test]
    fn character_source_into_date_target() {
        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        let ok = unsafe {
            convert_datetime_c(
                &utf8_col("2023-06-15"),
                SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Exact);
        assert_eq!(
            out,
            SqlDateStruct {
                year: 2023,
                month: 6,
                day: 15
            }
        );
    }

    #[test]
    fn impossible_calendar_dates_are_rejected() {
        for bad in ["2023-02-31", "2023-02-29", "2023-04-31", "2023-13-01"] {
            let mut out = SqlDateStruct::default();
            let mut ind: SqlLen = 0;
            let err = unsafe {
                convert_datetime_c(
                    &utf8_col(bad),
                    SQL_C_TYPE_DATE,
                    (&mut out as *mut SqlDateStruct).cast(),
                    &mut ind,
                )
            }
            .unwrap_err();
            assert_eq!(err, ConvError::InvalidCharacterValue, "{bad} was accepted");
        }

        // The leap day itself is still valid in a leap year.
        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &utf8_col("2024-02-29"),
                SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(out.day, 29);
    }

    /// `str::parse` accepts a leading `+`, which would admit components with no
    /// meaning (`+123` as a year, `+5` as a month).
    #[test]
    fn leading_plus_in_date_or_time_component_is_rejected() {
        for bad in ["+123-01-01", "2023-+5-01", "2023-01-+5"] {
            let mut out = SqlDateStruct::default();
            let mut ind: SqlLen = 0;
            let err = unsafe {
                convert_datetime_c(
                    &utf8_col(bad),
                    SQL_C_TYPE_DATE,
                    (&mut out as *mut SqlDateStruct).cast(),
                    &mut ind,
                )
            }
            .unwrap_err();
            assert_eq!(err, ConvError::InvalidCharacterValue, "{bad} was accepted");
        }
        for bad in ["+1:00:00", "01:+5:00", "01:00:+5"] {
            let mut out = SqlTimeStruct::default();
            let mut ind: SqlLen = 0;
            let err = unsafe {
                convert_datetime_c(
                    &utf8_col(bad),
                    SQL_C_TYPE_TIME,
                    (&mut out as *mut SqlTimeStruct).cast(),
                    &mut ind,
                )
            }
            .unwrap_err();
            assert_eq!(err, ConvError::InvalidCharacterValue, "{bad} was accepted");
        }
    }

    /// The little-endian limbs `DecimalParts` is built from must be reassembled
    /// into the same magnitude the wire carried, including a low limb that is
    /// negative as `i32`.
    #[test]
    fn decimal_limbs_are_reassembled_and_bounded() {
        use mssql_tds::datatypes::decoder::DecimalParts;

        let decimal = |is_positive, scale, words: &[i32]| {
            ColumnValues::Decimal(
                DecimalParts::try_from_words(is_positive, 38, scale, words).unwrap(),
            )
        };

        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        // 12345 scaled by 10^2 is 123.45, which truncates to 123.
        let ok = unsafe {
            convert_integer_c(
                &decimal(true, 2, &[12345]),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 123);

        unsafe {
            convert_integer_c(
                &decimal(false, 2, &[12345]),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(out, -123);

        // Two limbs, the low one negative as `i32`: the shift, the `|` and the
        // `as u32` reinterpretation all have to be right to land on 123456.322.
        // Same wire vector `mssql-tds` pins in `test_f64_conversion`.
        let ok = unsafe {
            convert_integer_c(
                &decimal(true, 5, &[-539_269_688, 2]),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 123_456);

        // A magnitude filling all four limbs exceeds `i128::MAX`. It has no
        // exact scaled form, so it reads as `f64` and lands far outside a
        // 32-bit target: out of range, not an illegal cast.
        let err = unsafe {
            convert_integer_c(
                &decimal(true, 0, &[-1, -1, -1, -1]),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);

        // The largest legal `decimal(38, 38)` magnitude (10^38 - 1) still fits
        // in `i128`, so it must keep its exact form rather than trip either the
        // range check above or the `f64` fallback.
        let ok = unsafe {
            convert_integer_c(
                &decimal(true, 38, &[-1, 160_047_679, 1_518_781_562, 1_262_177_448]),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 0);

        // Zero-padded limbs past the fourth carry no magnitude, so this path
        // agrees with the string rendering instead of refusing the value.
        let ok = unsafe {
            convert_integer_c(
                &decimal(true, 2, &[12345, 0, 0, 0, 0, 0]),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 123);
    }

    /// Multi-byte input must not panic while probing for a trailing UTC offset:
    /// the byte at `len - 6` can land inside a character, and a panic unwinding
    /// through the ODBC `extern "C"` boundary would abort the process.
    #[test]
    fn non_ascii_character_input_does_not_panic() {
        for target in [SQL_C_TYPE_DATE, SQL_C_TYPE_TIME, SQL_C_TYPE_TIMESTAMP] {
            let mut out = [0u8; 64];
            let mut ind: SqlLen = 0;
            let err = unsafe {
                convert_datetime_c(
                    &utf8_col("日aaaa"),
                    target,
                    out.as_mut_ptr().cast(),
                    &mut ind,
                )
            }
            .unwrap_err();
            assert_eq!(err, ConvError::InvalidCharacterValue, "target {target}");
        }
    }

    /// Rust parses these but SQL Server has no such literal, so they are bad
    /// text rather than values.
    #[test]
    fn non_finite_character_text_is_invalid_character_value() {
        for text in ["inf", "-inf", "Infinity", "NaN", "nan"] {
            let mut out: f64 = 0.0;
            let mut ind: SqlLen = 0;
            let err = unsafe {
                convert_float_c(
                    &utf8_col(text),
                    SQL_C_DOUBLE,
                    (&mut out as *mut f64).cast(),
                    &mut ind,
                )
            }
            .unwrap_err();
            assert_eq!(err, ConvError::InvalidCharacterValue, "{text}");
        }
    }

    /// msodbcsql reports a negative value into `SQL_C_BIT` as out of range even
    /// when it would truncate to zero.
    #[test]
    fn negative_into_bit_target_is_out_of_range() {
        let mut out: u8 = 9;
        let mut ind: SqlLen = 0;
        let err = unsafe {
            convert_integer_c(
                &utf8_col("-0.5"),
                SQL_C_BIT,
                (&mut out as *mut u8).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
    }

    /// `SQL_TIMESTAMP_STRUCT.fraction` is nanoseconds, so a character literal
    /// carries 9 exact digits and anything longer is rejected rather than
    /// silently truncated.
    #[test]
    fn nine_fractional_digits_are_exact_and_more_is_rejected() {
        let mut out = SqlTimestampStruct::default();
        let mut ind: SqlLen = 0;
        let ok = unsafe {
            convert_datetime_c(
                &utf8_col("2023-06-15 12:34:56.123456789"),
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Exact);
        assert_eq!(out.fraction, 123_456_789);

        let err = unsafe {
            convert_datetime_c(
                &utf8_col("2023-06-15 12:34:56.12345678901"),
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::InvalidCharacterValue);
    }

    /// Deliberate divergence: for every target except
    /// `SQL_C_SS_TIMESTAMPOFFSET` the parsed offset is validated and then
    /// ignored, so the wall-clock fields arrive as written. msodbcsql shifts
    /// them into the client machine's local zone instead, which makes the value
    /// depend on where the client runs.
    #[test]
    fn offset_is_ignored_for_non_offset_targets() {
        let mut out = SqlTimestampStruct::default();
        let mut ind: SqlLen = 0;
        let ok = unsafe {
            convert_datetime_c(
                &utf8_col("2023-01-01 12:34:56+05:30"),
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Exact);
        assert_eq!((out.year, out.month, out.day), (2023, 1, 1));
        assert_eq!((out.hour, out.minute, out.second), (12, 34, 56));
    }

    /// The offset bound is on the total, so `+14:30` fails here too even though
    /// the target never reads the offset back out. AB#47851 moved this rule
    /// into the shared parser; before that the fetch direction bounded hours
    /// and minutes independently and converted this literal. No SQL Server
    /// `datetimeoffset` renders such a value, so only a character column can
    /// carry one to this path.
    #[test]
    fn an_out_of_range_offset_is_rejected_for_non_offset_targets() {
        let mut out = SqlTimestampStruct::default();
        let mut ind: SqlLen = 0;
        let err = unsafe {
            convert_datetime_c(
                &utf8_col("2023-01-01 12:34:56+14:30"),
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::InvalidCharacterValue);
    }

    #[test]
    fn numeric_text_range_errors_leave_outputs_unchanged() {
        for text in ["1e400", "1e-999", "-1e-999"] {
            for target in [SQL_C_DOUBLE, SQL_C_FLOAT] {
                let mut out = [0xa5u8; 8];
                let mut ind: SqlLen = -999;
                let result = unsafe {
                    convert_float_c(&utf8_col(text), target, out.as_mut_ptr().cast(), &mut ind)
                };
                if cfg!(windows) && text != "1e400" {
                    assert_eq!(result, Ok(ConvOk::Exact));
                    let (value, width) = if target == SQL_C_DOUBLE {
                        (f64::from_ne_bytes(out), 8)
                    } else {
                        assert_eq!(&out[4..], &[0xa5; 4]);
                        (
                            f64::from(f32::from_ne_bytes(out[..4].try_into().unwrap())),
                            4,
                        )
                    };
                    assert_eq!(value, 0.0);
                    assert_eq!(value.is_sign_negative(), text.starts_with('-'));
                    assert_eq!(ind, width);
                } else {
                    assert_eq!(result, Err(ConvError::OutOfRange), "{text}: {target}");
                    assert_eq!(out, [0xa5; 8]);
                    assert_eq!(ind, -999);
                }
            }
        }
    }

    /// Character text that parses as a different temporal shape is bad text for
    /// this target (22018), not an illegal source/target pairing (07006).
    #[test]
    fn character_time_into_date_target_is_invalid_character_value() {
        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        let err = unsafe {
            convert_datetime_c(
                &utf8_col("12:00"),
                SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::InvalidCharacterValue);
    }

    /// A scale larger than any `i128` power of ten still truncates to zero
    /// rather than reporting the value as out of range.
    #[test]
    fn scale_beyond_i128_truncates_to_zero() {
        let mut out: i32 = -1;
        let mut ind: SqlLen = 0;
        let ok = unsafe {
            convert_integer_c(
                &utf8_col("0.000000000000000000000000000000000000001"),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out, 0);
    }

    #[test]
    fn character_source_into_timestamp_target() {
        let mut out = SqlTimestampStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &utf8_col("2023-06-15 12:34:56.1234567"),
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!((out.year, out.month, out.day), (2023, 6, 15));
        assert_eq!((out.hour, out.minute, out.second), (12, 34, 56));
        assert_eq!(out.fraction, 123_456_700);
    }

    #[test]
    fn character_source_iso_t_separator_and_offset() {
        let mut out = SqlSsTimestampoffsetStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &utf8_col("2023-01-01T12:34:56.1234567+05:30"),
                SQL_C_SS_TIMESTAMPOFFSET,
                (&mut out as *mut SqlSsTimestampoffsetStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        // A character literal already carries the local wall clock, so the
        // fields are used as written.
        assert_eq!((out.year, out.month, out.day), (2023, 1, 1));
        assert_eq!((out.hour, out.minute, out.second), (12, 34, 56));
        assert_eq!((out.timezone_hour, out.timezone_minute), (5, 30));
    }

    #[test]
    fn character_source_time_only_into_time_target() {
        let mut out = SqlSsTime2Struct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &utf8_col("13:45:30.1234567"),
                SQL_C_SS_TIME2,
                (&mut out as *mut SqlSsTime2Struct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(
            out,
            SqlSsTime2Struct {
                hour: 13,
                minute: 45,
                second: 30,
                fraction: 123_456_700
            }
        );
    }

    #[test]
    fn character_source_into_date_target_truncates_time() {
        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        let ok = unsafe {
            convert_datetime_c(
                &utf8_col("2023-06-15 12:34:56"),
                SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out.day, 15);
    }

    #[test]
    fn invalid_datetime_literals_are_rejected() {
        for bad in [
            "not-a-date",
            "2023-13-01",       // month out of range
            "2023-06-32",       // day out of range
            "2023-06-15 25:00", // hour out of range
            "23-06-15",         // year not 4 digits
            "",
        ] {
            let mut out = SqlTimestampStruct::default();
            let mut ind: SqlLen = 0;
            let err = unsafe {
                convert_datetime_c(
                    &utf8_col(bad),
                    SQL_C_TYPE_TIMESTAMP,
                    (&mut out as *mut SqlTimestampStruct).cast(),
                    &mut ind,
                )
            }
            .unwrap_err();
            assert_eq!(err, ConvError::InvalidCharacterValue, "input: {bad:?}");
        }
    }

    #[test]
    fn binary_source_into_numeric_target_is_restricted() {
        let mut out: f64 = 0.0;
        let mut ind: SqlLen = 0;
        let err = conv_f(
            &ColumnValues::Bytes(vec![1, 2, 3]),
            SQL_C_DOUBLE,
            (&mut out as *mut f64).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::Restricted);
    }

    /// The reachable wide-decimal case: the decoder validates limb count but
    /// never the magnitude against `precision`, so 16 bytes of `0xFF` arrives
    /// intact from a non-conforming server. It exceeds `i128::MAX`, so there is
    /// no exact scaled form — but msodbcsql's `ConvertToFloat` accumulates all
    /// four words into a double and succeeds, so a float target must too.
    #[test]
    fn wide_decimal_into_float_target_matches_msodbcsql() {
        use mssql_tds::datatypes::decoder::DecimalParts;

        let mut out: f64 = 0.0;
        let mut ind: SqlLen = 0;
        let ret = conv_f(
            &ColumnValues::Decimal(DecimalParts::new(true, 38, 0, u128::MAX)),
            SQL_C_DOUBLE,
            (&mut out as *mut f64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(out, u128::MAX as f64);
    }

    /// A `tinyint` source needs no range check, so the byte copies through and a
    /// value above 127 survives. The application reads it back as whatever
    /// signedness it declared its own storage to be.
    #[test]
    fn tinyint_c_target_transfers_a_tinyint_byte_unchanged() {
        let mut out: i8 = 0;
        let mut ind: SqlLen = 0;
        let ret = conv(
            &ColumnValues::TinyInt(200),
            SQL_C_TINYINT,
            (&mut out as *mut i8).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(out as u8, 200);

        // The unsigned spelling takes the same value.
        let mut out: u8 = 0;
        let ret = conv(
            &ColumnValues::TinyInt(200),
            SQL_C_UTINYINT,
            (&mut out as *mut u8).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(out, 200);
    }

    /// The copy-through is scoped to a `tinyint` source. Any other source must be
    /// narrowed, and that narrowing is signed - matching msodbcsql, whose
    /// exemption requires the opposite side to be a tinyint flavour.
    #[test]
    fn tinyint_c_target_is_signed_for_other_sources() {
        let mut out: i8 = 0;
        let mut ind: SqlLen = 0;
        let err = conv(
            &ColumnValues::Int(200),
            SQL_C_TINYINT,
            (&mut out as *mut i8).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);

        // A negative value from a wider source still round-trips as signed.
        let ret = conv(
            &ColumnValues::Int(-1),
            SQL_C_TINYINT,
            (&mut out as *mut i8).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(out, -1);
    }

    #[test]
    fn signed_tinyint_target_rejects_over_127() {
        let mut out: i8 = 0;
        let mut ind: SqlLen = 0;
        let err = conv(
            &ColumnValues::TinyInt(200),
            SQL_C_STINYINT,
            (&mut out as *mut i8).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
    }

    #[test]
    fn float_target_overflow_is_out_of_range() {
        // A finite f64 beyond the f32 range must report 22003, not infinity.
        let mut out: f32 = 0.0;
        let mut ind: SqlLen = 0;
        let err = conv_f(
            &ColumnValues::Float(1.0e40),
            SQL_C_FLOAT,
            (&mut out as *mut f32).cast(),
            &mut ind,
        )
        .unwrap_err();
        assert_eq!(err, ConvError::OutOfRange);
    }

    #[test]
    fn float_target_underflow_is_out_of_range() {
        for v in [1.0e-40f64, -1.0e-40] {
            let mut out: f32 = 9.0;
            let mut ind: SqlLen = -99;
            let err = conv_f(
                &ColumnValues::Float(v),
                SQL_C_FLOAT,
                (&mut out as *mut f32).cast(),
                &mut ind,
            )
            .unwrap_err();
            assert_eq!(err, ConvError::OutOfRange, "value {v}");
            // A rejected conversion writes neither the buffer nor the indicator.
            assert_eq!(out, 9.0);
            assert_eq!(ind, -99);
        }

        // Zero is not underflow, and `SQL_C_DOUBLE` never narrows so it takes
        // the same value unchanged.
        let mut out: f32 = 9.0;
        let mut ind: SqlLen = 0;
        conv_f(
            &ColumnValues::Float(0.0),
            SQL_C_FLOAT,
            (&mut out as *mut f32).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(out, 0.0);

        let mut wide: f64 = 0.0;
        conv_f(
            &ColumnValues::Float(1.0e-40),
            SQL_C_DOUBLE,
            (&mut wide as *mut f64).cast(),
            &mut ind,
        )
        .unwrap();
        assert_eq!(wide, 1.0e-40);
    }

    // ---- GUID ------------------------------------------------------------
    #[test]
    fn uuid_to_guid_struct() {
        use uuid::Uuid;
        let u = Uuid::parse_str("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let mut out = SqlGuid::default();
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            convert_guid_c(
                &ColumnValues::Uuid(u),
                SQL_C_GUID,
                (&mut out as *mut SqlGuid).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(out.data1, 0x0011_2233);
        assert_eq!(out.data2, 0x4455);
        assert_eq!(out.data3, 0x6677);
        assert_eq!(out.data4, [0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        assert_eq!(ind, std::mem::size_of::<SqlGuid>() as SqlLen);
    }

    #[test]
    fn guid_wrong_target_unsupported() {
        use uuid::Uuid;
        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let err = unsafe {
            convert_guid_c(
                &ColumnValues::Uuid(Uuid::nil()),
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::NotHandledHere);
    }

    // ---- Date / time -----------------------------------------------------
    #[test]
    fn date_to_date_struct() {
        use mssql_tds::datatypes::column_values::SqlDate;
        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            convert_datetime_c(
                &ColumnValues::Date(SqlDate::create(738_685).unwrap()),
                SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ret, ConvOk::Exact);
        assert_eq!(
            out,
            SqlDateStruct {
                year: 2023,
                month: 6,
                day: 15
            }
        );
        assert_eq!(ind, std::mem::size_of::<SqlDateStruct>() as SqlLen);
    }

    #[test]
    fn time_to_ss_time2_struct() {
        use mssql_tds::datatypes::column_values::SqlTime;
        // 13:45:30.1234567 in 100 ns ticks since midnight.
        let ticks = ((13 * 3600 + 45 * 60 + 30) as u64) * 10_000_000 + 1_234_567;
        let mut out = SqlSsTime2Struct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &ColumnValues::Time(SqlTime {
                    time_nanoseconds: ticks,
                    scale: 7,
                }),
                SQL_C_SS_TIME2,
                (&mut out as *mut SqlSsTime2Struct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(
            out,
            SqlSsTime2Struct {
                hour: 13,
                minute: 45,
                second: 30,
                fraction: 123_456_700
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_process_timezone_controls_timestamp_date() {
        const CHILD_ENV: &str = "MSSQL_ODBC_TZ_DATE_CHILD";
        const TEST_NAME: &str =
            "conversion::fetch_convert::tests::windows_process_timezone_controls_timestamp_date";

        if std::env::var_os(CHILD_ENV).is_none() {
            for timezone in ["UTC-12", "UTC+12"] {
                let output = std::process::Command::new(
                    std::env::current_exe().expect("test executable should have a path"),
                )
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_ENV, "1")
                .env("TZ", timezone)
                .output()
                .expect("child test process should start");
                assert!(
                    output.status.success(),
                    "child failed for {timezone}:\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                if String::from_utf8_lossy(&output.stdout).contains("TZ_DATE_VERIFIED") {
                    return;
                }
            }
            panic!("neither extreme TZ setting differed from the machine-local calendar date");
        }

        let crt_date = current_local_date().expect("CRT should provide the process-local date");
        let machine = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let machine_date = (
            i16::try_from(machine.wYear).expect("SYSTEMTIME year should fit"),
            machine.wMonth,
            machine.wDay,
        );
        if crt_date == machine_date {
            return;
        }

        use mssql_tds::datatypes::column_values::SqlTime;
        for value in [
            ColumnValues::Time(SqlTime {
                time_nanoseconds: 0,
                scale: 0,
            }),
            utf8_col("00:00:00"),
        ] {
            let mut out = SqlTimestampStruct::default();
            let mut ind: SqlLen = 0;
            unsafe {
                convert_datetime_c(
                    &value,
                    SQL_C_TYPE_TIMESTAMP,
                    (&mut out as *mut SqlTimestampStruct).cast(),
                    &mut ind,
                )
            }
            .expect("time-to-timestamp conversion should succeed");
            assert_eq!((out.year, out.month, out.day), crt_date);
            assert_ne!((out.year, out.month, out.day), machine_date);
        }
        println!("TZ_DATE_VERIFIED");
    }

    #[test]
    fn native_time_to_timestampoffset_uses_today_and_zero_offset() {
        let value = ColumnValues::Time(SqlTime {
            time_nanoseconds: 452_961_234_567,
            scale: 7,
        });
        let mut out = SqlSsTimestampoffsetStruct::default();
        let mut indicator = -42;
        let before = current_local_date().unwrap();
        assert_eq!(
            unsafe {
                convert_datetime_c(
                    &value,
                    SQL_C_SS_TIMESTAMPOFFSET,
                    (&mut out as *mut SqlSsTimestampoffsetStruct).cast(),
                    &mut indicator,
                )
            },
            Ok(ConvOk::Exact)
        );
        let after = current_local_date().unwrap();
        assert!([before, after].contains(&(out.year, out.month, out.day)));
        assert_eq!((out.hour, out.minute, out.second), (12, 34, 56));
        assert_eq!(out.fraction, 123_456_700);
        assert_eq!((out.timezone_hour, out.timezone_minute), (0, 0));
        assert_eq!(
            indicator,
            SqlLen::try_from(std::mem::size_of::<SqlSsTimestampoffsetStruct>()).unwrap()
        );
    }

    #[test]
    fn datetime2_to_timestamp_struct() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlTime};
        // 01:02:03.5 in 100 ns ticks since midnight.
        let ticks = ((3600 + 2 * 60 + 3) as u64) * 10_000_000 + 5_000_000;
        let mut out = SqlTimestampStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &ColumnValues::DateTime2(SqlDateTime2 {
                    days: 738_685,
                    time: SqlTime {
                        time_nanoseconds: ticks,
                        scale: 7,
                    },
                }),
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(
            out,
            SqlTimestampStruct {
                year: 2023,
                month: 6,
                day: 15,
                hour: 1,
                minute: 2,
                second: 3,
                fraction: 500_000_000,
            }
        );
    }

    #[test]
    fn datetimeoffset_to_ss_struct() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlDateTimeOffset, SqlTime};
        let mut out = SqlSsTimestampoffsetStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 730_178,
                        time: SqlTime {
                            time_nanoseconds: 0,
                            scale: 7,
                        },
                    },
                    offset: -330, // -05:30
                }),
                SQL_C_SS_TIMESTAMPOFFSET,
                (&mut out as *mut SqlSsTimestampoffsetStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        // UTC 2000-02-29 00:00 at -05:30 is local 2000-02-28 18:30, so the
        // negative offset must borrow a day.
        assert_eq!(out.year, 2000);
        assert_eq!(out.month, 2);
        assert_eq!(out.day, 28);
        assert_eq!(out.hour, 18);
        assert_eq!(out.minute, 30);
        assert_eq!(out.timezone_hour, -5);
        assert_eq!(out.timezone_minute, -30);
    }

    #[test]
    fn datetimeoffset_matches_msodbcsql_wall_clock() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlDateTimeOffset, SqlTime};
        // SELECT CAST('2023-01-01 12:34:56.1234567 +05:30' AS datetimeoffset(7))
        // msodbcsql18 -> 2023-01-01 12:34:56.123456700 +05:30
        // Stored UTC is 2023-01-01 07:04:56.1234567 with offset +330.
        let utc_ticks = ((7 * 3600 + 4 * 60 + 56) as u64) * 10_000_000 + 1_234_567;
        let mut out = SqlSsTimestampoffsetStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 738_520, // 2023-01-01
                        time: SqlTime {
                            time_nanoseconds: utc_ticks,
                            scale: 7,
                        },
                    },
                    offset: 330,
                }),
                SQL_C_SS_TIMESTAMPOFFSET,
                (&mut out as *mut SqlSsTimestampoffsetStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!((out.year, out.month, out.day), (2023, 1, 1));
        assert_eq!((out.hour, out.minute, out.second), (12, 34, 56));
        assert_eq!(out.fraction, 123_456_700);
        assert_eq!((out.timezone_hour, out.timezone_minute), (5, 30));
    }

    #[test]
    fn datetimeoffset_negative_offset_rolls_day_backward() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlDateTimeOffset, SqlTime};
        // UTC 2023-06-15 02:00 at -05:00 is local 2023-06-14 21:00.
        let mut out = SqlSsTimestampoffsetStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 738_685,
                        time: SqlTime {
                            time_nanoseconds: 2 * 3600 * 10_000_000,
                            scale: 7,
                        },
                    },
                    offset: -300,
                }),
                SQL_C_SS_TIMESTAMPOFFSET,
                (&mut out as *mut SqlSsTimestampoffsetStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!((out.year, out.month, out.day), (2023, 6, 14));
        assert_eq!((out.hour, out.minute), (21, 0));
        assert_eq!((out.timezone_hour, out.timezone_minute), (-5, 0));
    }

    #[test]
    fn datetime2_into_date_target_reports_truncation() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlTime};
        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        let ok = unsafe {
            convert_datetime_c(
                &ColumnValues::DateTime2(SqlDateTime2 {
                    days: 738_685,
                    time: SqlTime {
                        time_nanoseconds: ((12 * 3600 + 34 * 60 + 56) as u64) * 10_000_000,
                        scale: 7,
                    },
                }),
                SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!(out.day, 15);
    }

    #[test]
    fn datetime2_into_time_target_reports_fraction_truncation() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlTime};
        let mut out = SqlTimeStruct::default();
        let mut ind: SqlLen = 0;
        let ok = unsafe {
            convert_datetime_c(
                &ColumnValues::DateTime2(SqlDateTime2 {
                    days: 738_685,
                    time: SqlTime {
                        time_nanoseconds: ((12 * 3600 + 34 * 60 + 56) as u64) * 10_000_000
                            + 1_234_567,
                        scale: 7,
                    },
                }),
                SQL_C_TYPE_TIME,
                (&mut out as *mut SqlTimeStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        // SQL_TIME_STRUCT cannot carry the fraction.
        assert_eq!(ok, ConvOk::Truncated);
        assert_eq!((out.hour, out.minute, out.second), (12, 34, 56));
    }

    #[test]
    fn character_rendering_pads_to_declared_scale() {
        use mssql_tds::datatypes::column_values::{
            SqlDateTime, SqlDateTime2, SqlSmallDateTime, SqlTime,
        };
        // datetime2(7) with a whole-second value still renders 7 digits.
        let p = extract_datetime_parts(&ColumnValues::DateTime2(SqlDateTime2 {
            days: 738_685,
            time: SqlTime {
                time_nanoseconds: 12 * 3600 * 10_000_000,
                scale: 7,
            },
        }))
        .unwrap();
        let s = format_datetime_parts(&p);
        assert_eq!(s, "2023-06-15 12:00:00.0000000");
        assert_eq!(s.len(), 27);

        // datetime2(3) renders exactly 3.
        let p = extract_datetime_parts(&ColumnValues::DateTime2(SqlDateTime2 {
            days: 738_685,
            time: SqlTime {
                time_nanoseconds: 12 * 3600 * 10_000_000 + 1_000_000,
                scale: 3,
            },
        }))
        .unwrap();
        assert_eq!(format_datetime_parts(&p), "2023-06-15 12:00:00.100");

        // Legacy `datetime` is always scale 3.
        let p = extract_datetime_parts(&ColumnValues::DateTime(SqlDateTime {
            days: 45_090, // 2023-06-15
            time: 12 * 3600 * 300,
        }))
        .unwrap();
        assert_eq!(format_datetime_parts(&p), "2023-06-15 12:00:00.000");

        // `smalldatetime` is scale 0: no fractional part at all.
        let p = extract_datetime_parts(&ColumnValues::SmallDateTime(SqlSmallDateTime {
            days: 45_090,
            time: 12 * 60,
        }))
        .unwrap();
        assert_eq!(format_datetime_parts(&p), "2023-06-15 12:00:00");
    }

    #[test]
    fn datetimeoffset_positive_offset_rolls_day_forward() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlDateTimeOffset, SqlTime};
        let mut out = SqlSsTimestampoffsetStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 738_685, // 2023-06-15 UTC
                        time: SqlTime {
                            // 22:00:00 UTC
                            time_nanoseconds: 22 * 3600 * 10_000_000,
                            scale: 7,
                        },
                    },
                    offset: 330, // +05:30 -> local 2023-06-16 03:30
                }),
                SQL_C_SS_TIMESTAMPOFFSET,
                (&mut out as *mut SqlSsTimestampoffsetStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!((out.year, out.month, out.day), (2023, 6, 16));
        assert_eq!((out.hour, out.minute), (3, 30));
        assert_eq!((out.timezone_hour, out.timezone_minute), (5, 30));
    }

    #[test]
    fn datetimeoffset_out_of_range_after_offset_is_rejected() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlDateTimeOffset, SqlTime};
        let mut out = SqlSsTimestampoffsetStruct::default();
        let mut ind: SqlLen = 0;
        // 0001-01-01 00:00 UTC with a negative offset falls before the minimum
        // representable date.
        let err = unsafe {
            convert_datetime_c(
                &ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 0,
                        time: SqlTime {
                            time_nanoseconds: 0,
                            scale: 7,
                        },
                    },
                    offset: -60,
                }),
                SQL_C_SS_TIMESTAMPOFFSET,
                (&mut out as *mut SqlSsTimestampoffsetStruct).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::InvalidDatetimeFormat);
    }

    #[test]
    fn datetimeoffset_overflowing_time_is_rejected_not_panicked() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlDateTimeOffset, SqlTime};
        // A corrupt/hostile server can decode a `time_nanoseconds` near the i64
        // ceiling (the decoder derives the time width from the row length byte,
        // not the column scale). Applying a positive offset used to overflow the
        // i64 tick addition and panic across the FFI boundary; it must now be
        // rejected as an out-of-range conversion instead.
        let mut out = SqlSsTimestampoffsetStruct::default();
        let mut ind: SqlLen = 0;
        let err = unsafe {
            convert_datetime_c(
                &ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 0,
                        time: SqlTime {
                            time_nanoseconds: i64::MAX as u64,
                            scale: 7,
                        },
                    },
                    offset: 60,
                }),
                SQL_C_SS_TIMESTAMPOFFSET,
                (&mut out as *mut SqlSsTimestampoffsetStruct).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::InvalidDatetimeFormat);
    }

    #[test]
    fn datetimeoffset_checked_arithmetic_matches_wide_arithmetic() {
        let day_ticks = u64::try_from(TICKS_PER_DAY).unwrap();
        for days in [0, 1, 738_685, 3_652_057, 3_652_058, u32::MAX] {
            for ticks in [
                0,
                1,
                day_ticks - 1,
                day_ticks,
                day_ticks * 3_652_059,
                u64::try_from(i64::MAX).unwrap() - 1,
                u64::try_from(i64::MAX).unwrap(),
                u64::MAX,
            ] {
                for offset in [i16::MIN, -840, -1, 0, 1, 840, i16::MAX] {
                    let value = SqlDateTimeOffset {
                        datetime2: SqlDateTime2 {
                            days,
                            time: SqlTime {
                                time_nanoseconds: ticks,
                                scale: 7,
                            },
                        },
                        offset,
                    };
                    let wide_ticks = i128::from(ticks) + i128::from(offset) * 60 * 10_000_000;
                    let wide_days =
                        i128::from(days) + wide_ticks.div_euclid(i128::from(TICKS_PER_DAY));
                    let actual = datetimeoffset_parts(&value);
                    if i64::from(days) <= MAX_DAYS_SINCE_0001
                        && ticks < day_ticks
                        && (-840..=840).contains(&offset)
                        && (0..=i128::from(MAX_DAYS_SINCE_0001)).contains(&wide_days)
                    {
                        let actual = actual.unwrap();
                        let date = civil_from_days_since_0001(i64::try_from(wide_days).unwrap());
                        let time = hms_from_ticks_100ns(
                            u64::try_from(wide_ticks.rem_euclid(i128::from(TICKS_PER_DAY)))
                                .unwrap(),
                        );
                        assert_eq!(
                            (actual.year, actual.month, actual.day),
                            (date.year, date.month, date.day)
                        );
                        assert_eq!(
                            (
                                actual.hour,
                                actual.minute,
                                actual.second,
                                actual.fraction_ns
                            ),
                            (time.hour, time.minute, time.second, time.fraction_ns)
                        );
                        assert_eq!(
                            (actual.tz_hour, actual.tz_minute),
                            (offset / 60, offset % 60)
                        );
                    } else {
                        assert_eq!(
                            actual,
                            Err(ConvError::InvalidDatetimeFormat),
                            "days={days}, ticks={ticks}, offset={offset}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_temporal_fields_leave_every_target_and_indicator_untouched() {
        use mssql_tds::datatypes::column_values::{SqlDateTime, SqlSmallDateTime};

        let invalid_values = [
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 3_652_059,
                time: SqlTime {
                    time_nanoseconds: 0,
                    scale: 7,
                },
            }),
            ColumnValues::DateTime2(SqlDateTime2 {
                days: u32::MAX,
                time: SqlTime {
                    time_nanoseconds: 0,
                    scale: 7,
                },
            }),
            ColumnValues::Time(SqlTime {
                time_nanoseconds: u64::try_from(TICKS_PER_DAY).unwrap(),
                scale: 7,
            }),
            ColumnValues::Time(SqlTime {
                time_nanoseconds: u64::MAX,
                scale: 7,
            }),
            ColumnValues::Time(SqlTime {
                time_nanoseconds: 0,
                scale: 8,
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
                    days: 3_652_058,
                    time: SqlTime {
                        time_nanoseconds: u64::try_from(TICKS_PER_DAY).unwrap() - 1,
                        scale: 7,
                    },
                },
                offset: 1,
            }),
            ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: 0,
                    time: SqlTime {
                        time_nanoseconds: 0,
                        scale: 7,
                    },
                },
                offset: -1,
            }),
            ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: 1,
                    time: SqlTime {
                        time_nanoseconds: u64::try_from(TICKS_PER_DAY).unwrap(),
                        scale: 7,
                    },
                },
                offset: 0,
            }),
            ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: 1,
                    time: SqlTime {
                        time_nanoseconds: 0,
                        scale: 7,
                    },
                },
                offset: 841,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: i32::MIN,
                time: 0,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: -53_691,
                time: 0,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: i32::MAX,
                time: 0,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: 0,
                time: 24 * 60 * 60 * 300,
            }),
            ColumnValues::SmallDateTime(SqlSmallDateTime {
                days: 0,
                time: 24 * 60,
            }),
        ];

        for value in invalid_values {
            for target in [
                SQL_C_TYPE_DATE,
                SQL_C_DATE,
                SQL_C_TYPE_TIME,
                SQL_C_TIME,
                SQL_C_SS_TIME2,
                SQL_C_TYPE_TIMESTAMP,
                SQL_C_TIMESTAMP,
                SQL_C_SS_TIMESTAMPOFFSET,
            ] {
                let mut output = [0xA5_u8; 32];
                let mut indicator = -42;
                let result = unsafe {
                    convert_datetime_c(&value, target, output.as_mut_ptr().cast(), &mut indicator)
                };
                assert_eq!(
                    result,
                    Err(
                        if matches!(value, ColumnValues::Time(_))
                            && matches!(target, SQL_C_TYPE_DATE | SQL_C_DATE)
                        {
                            ConvError::Restricted
                        } else {
                            ConvError::InvalidDatetimeFormat
                        }
                    ),
                    "{value:?}, target={target}"
                );
                assert_eq!(output, [0xA5; 32]);
                assert_eq!(indicator, -42);
            }
        }
    }

    #[test]
    fn decoded_temporal_scales_are_limited_to_seven() {
        for scale in 0..=u8::MAX {
            let time = SqlTime {
                time_nanoseconds: 0,
                scale,
            };
            let datetime2 = SqlDateTime2 {
                days: 0,
                time: time.clone(),
            };
            let offset = SqlDateTimeOffset {
                datetime2: datetime2.clone(),
                offset: 0,
            };
            for result in [
                time_parts(&time),
                datetime2_parts(&datetime2),
                datetimeoffset_parts(&offset),
            ] {
                if scale <= 7 {
                    assert_eq!(result.unwrap().scale, scale);
                } else {
                    assert_eq!(result, Err(ConvError::InvalidDatetimeFormat));
                }
            }
        }
    }

    #[test]
    fn temporal_extraction_checks_boundaries_before_narrowing() {
        assert_eq!(
            checked_date_parts(-1),
            Err(ConvError::InvalidDatetimeFormat)
        );
        assert_eq!(
            checked_date_parts(MAX_DAYS_SINCE_0001 + 1),
            Err(ConvError::InvalidDatetimeFormat)
        );
        for (days, expected) in [(0, (1, 1, 1)), (3_652_058, (9999, 12, 31))] {
            let date = SqlDate::create(days).unwrap();
            let parts = date_parts(&date).unwrap();
            assert_eq!((parts.year, parts.month, parts.day), expected);
            let parts = datetime2_parts(&SqlDateTime2 {
                days,
                time: SqlTime {
                    time_nanoseconds: u64::try_from(TICKS_PER_DAY).unwrap() - 1,
                    scale: 7,
                },
            })
            .unwrap();
            assert_eq!((parts.year, parts.month, parts.day), expected);
            assert_eq!(
                (parts.hour, parts.minute, parts.second, parts.fraction_ns),
                (23, 59, 59, 999_999_900)
            );
        }
        assert_eq!(
            extract_datetime_parts(&ColumnValues::Int(1)),
            Err(ConvError::Restricted)
        );
    }

    #[test]
    fn legacy_datetime_lower_bound_does_not_restrict_datetime2() {
        use mssql_tds::datatypes::column_values::SqlDateTime;
        let parts = extract_datetime_parts(&ColumnValues::DateTime(SqlDateTime {
            days: -53_690,
            time: 0,
        }))
        .unwrap();
        assert_eq!((parts.year, parts.month, parts.day), (1753, 1, 1));
        let parts = datetime2_parts(&SqlDateTime2 {
            days: 0,
            time: SqlTime {
                time_nanoseconds: 0,
                scale: 7,
            },
        })
        .unwrap();
        assert_eq!((parts.year, parts.month, parts.day), (1, 1, 1));
    }

    #[test]
    fn datetime_legacy_epoch_and_ticks() {
        use mssql_tds::datatypes::column_values::SqlDateTime;
        // days = 0 -> 1900-01-01; time = 300 ticks -> 1 second past midnight.
        let mut out = SqlTimestampStruct::default();
        let mut ind: SqlLen = 0;
        unsafe {
            convert_datetime_c(
                &ColumnValues::DateTime(SqlDateTime { days: 0, time: 300 }),
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                &mut ind,
            )
        }
        .unwrap();
        assert_eq!(out.year, 1900);
        assert_eq!(out.month, 1);
        assert_eq!(out.day, 1);
        assert_eq!(out.second, 1);
    }

    #[test]
    fn datetime_legacy_fraction_rounds_to_milliseconds() {
        use mssql_tds::datatypes::column_values::SqlDateTime;

        for ticks in 0u32..300 {
            let expected_fraction = ((ticks * 20 + 3) / 6) * 1_000_000;
            let mut out = SqlTimestampStruct::default();
            let mut ind: SqlLen = 0;
            unsafe {
                convert_datetime_c(
                    &ColumnValues::DateTime(SqlDateTime {
                        days: 0,
                        time: ticks,
                    }),
                    SQL_C_TYPE_TIMESTAMP,
                    (&mut out as *mut SqlTimestampStruct).cast(),
                    &mut ind,
                )
            }
            .unwrap();
            assert_eq!(out.fraction, expected_fraction, "ticks: {ticks}");
        }
    }

    #[test]
    fn time_into_date_target_is_restricted() {
        use mssql_tds::datatypes::column_values::SqlTime;
        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        let err = unsafe {
            convert_datetime_c(
                &ColumnValues::Time(SqlTime {
                    time_nanoseconds: 0,
                    scale: 0,
                }),
                SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                &mut ind,
            )
        }
        .unwrap_err();
        assert_eq!(err, ConvError::Restricted);
    }

    #[test]
    fn format_datetime_parts_timestamp_with_fraction() {
        let p = extract_datetime_parts(&{
            use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlTime};
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 738_685,
                time: SqlTime {
                    time_nanoseconds: 1_234_567,
                    scale: 7,
                },
            })
        })
        .unwrap();
        assert_eq!(format_datetime_parts(&p), "2023-06-15 00:00:00.1234567");
    }
}
