// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Arrow-input bulk copy adapter.
//!
//! Implements [`BulkLoadRow`] over a [`RecordBatch`] so the TDS write path can
//! consume Arrow-shaped data without round-tripping through Python tuples. The
//! per-cell `is_instance_of` cascade and per-cell `extract::<i64>()` of the
//! tuple path are replaced with one type-dispatch per column per batch
//! ([`ColumnPlan`]) followed by typed buffer reads.

use std::sync::Arc;

use arrow::array::{
    Array, BinaryArray, BinaryViewArray, BooleanArray, Date32Array, Date64Array, Decimal128Array,
    FixedSizeBinaryArray, FixedSizeListArray, Float32Array, Float64Array, Int8Array, Int16Array,
    Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, RecordBatch, StringArray,
    StringViewArray, Time32MillisecondArray, Time32SecondArray, Time64MicrosecondArray,
    Time64NanosecondArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use async_trait::async_trait;
use mssql_tds::connection::bulk_copy::{BulkLoadRow, ResolvedColumnMapping};
use mssql_tds::core::TdsResult;
use mssql_tds::datatypes::bulk_copy_metadata::{BulkCopyColumnMetadata, SqlDbType};
use mssql_tds::datatypes::column_values::{
    ColumnValues, SqlDate, SqlDateTime, SqlDateTime2, SqlDateTimeOffset, SqlMoney,
    SqlSmallDateTime, SqlSmallMoney, SqlTime, SqlXml,
};
use mssql_tds::datatypes::decoder::DecimalParts;
use mssql_tds::datatypes::sql_json::SqlJson;
use mssql_tds::datatypes::sql_string::SqlString;
use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
use mssql_tds::error::Error;
use mssql_tds::message::bulk_load::StreamingBulkLoadWriter;
use uuid::Uuid;

/// Days from `0001-01-01` to `1970-01-01` (UNIX epoch). Arrow `Date32` stores
/// days since the epoch; SQL `date` stores days since `0001-01-01`.
const EPOCH_DAYS_FROM_YEAR_ONE: i32 = 719_162;

/// 100-ns ticks per second. SQL Server `time`/`datetime2`/`datetimeoffset`
/// store time as 100-ns units; the [`SqlTime::time_nanoseconds`] field is
/// misnamed and actually holds 100-ns ticks.
const TICKS_PER_SECOND: u64 = 10_000_000;

/// Per-column dispatch cached at batch boundary so per-row work is a buffer
/// read plus one [`StreamingBulkLoadWriter::write_column_value`] call.
#[derive(Debug, Clone)]
pub struct ColumnPlan {
    /// Source ordinal in the [`RecordBatch`].
    pub source_index: usize,
    /// Destination column index in the table.
    pub destination_index: usize,
    /// Per-cell extraction strategy resolved from `(arrow type, sql type)`.
    pub kind: ColumnPlanKind,
}

/// Per-cell extraction strategy. Variant data is intentionally minimal because
/// the arrow array is borrowed from the [`RecordBatch`] at write time.
#[derive(Debug, Clone, Copy)]
pub enum ColumnPlanKind {
    Int8,
    Int16,
    Int32,
    Int64,
    UInt8,
    UInt16,
    UInt32,
    /// Arrow `uint64` -> SQL `bigint`. Values > `i64::MAX` are rejected (A2).
    UInt64,
    Float32,
    Vector {
        base_type: VectorBaseType,
    },
    Float64,
    Bool,
    /// UTF-8 → NVARCHAR (SQL Server stores UTF-16LE internally).
    Utf8Nvarchar,
    /// UTF-8 → VARCHAR.
    Utf8VarChar,
    LargeUtf8Nvarchar,
    LargeUtf8VarChar,
    Utf8ViewNvarchar,
    Utf8ViewVarChar,
    Binary,
    LargeBinary,
    BinaryView,
    /// Arrow `date32` → SQL `date`.
    Date32,
    /// Arrow `date64` (ms) → SQL `date`.
    Date64,
    /// Arrow `timestamp` without timezone → SQL `datetime2(scale)`.
    TimestampDateTime2 {
        unit: TimeUnit,
        scale: u8,
    },
    /// Arrow `timestamp` with timezone → SQL `datetimeoffset(scale)`.
    /// Arrow's timestamp values are always UTC; offset is encoded as 0.
    TimestampDateTimeOffset {
        unit: TimeUnit,
        scale: u8,
    },
    /// Arrow `time32`/`time64` → SQL `time(scale)`.
    Time {
        unit: TimeUnit,
        scale: u8,
    },
    /// Arrow `decimal128(_, s)` → SQL `decimal`/`numeric`. The stored Arrow
    /// scale is used to format the raw value; the destination column's
    /// precision/scale (and decimal-vs-numeric choice) are applied at write time.
    Decimal128 {
        scale: u8,
    },
    /// Arrow `fixed_size_binary(16)` → SQL `uniqueidentifier`.
    FixedBin16Uuid,
    /// Arrow `decimal128(_, s)` → SQL `money` (scaled ×10⁴, 64-bit).
    Money {
        scale: u8,
    },
    /// Arrow `decimal128(_, s)` → SQL `smallmoney` (scaled ×10⁴, 32-bit).
    SmallMoney {
        scale: u8,
    },
    /// Arrow tz-naive `timestamp` → SQL `datetime` (days since 1900 + 1/300s ticks).
    DateTime {
        unit: TimeUnit,
    },
    /// Arrow tz-naive `timestamp` → SQL `smalldatetime` (days since 1900 + minutes).
    SmallDateTime {
        unit: TimeUnit,
    },
    /// Arrow `utf8`/`large_utf8`/`utf8_view` → SQL `xml`.
    Xml,
    /// Arrow `utf8`/`large_utf8`/`utf8_view` → SQL `json`.
    Json,
    /// Arrow `utf8`/`large_utf8`/`utf8_view` GUID text → SQL `uniqueidentifier`.
    Utf8Uuid,
    /// All-null arrow column.
    Null,
}

/// Build one [`ColumnPlan`] per resolved mapping. Fails fast on any
/// (arrow type, sql type) pair the row-major path doesn't support.
pub fn build_column_plans(
    schema: &Schema,
    dest: &[BulkCopyColumnMetadata],
    mappings: &[ResolvedColumnMapping],
) -> TdsResult<Vec<ColumnPlan>> {
    mappings
        .iter()
        .map(|m| {
            let field = schema.fields().get(m.source_index).ok_or_else(|| {
                Error::UsageError(format!(
                    "Arrow source column index {} out of bounds (schema has {} fields)",
                    m.source_index,
                    schema.fields().len()
                ))
            })?;
            let dest_meta = dest.get(m.destination_index).ok_or_else(|| {
                Error::UsageError(format!(
                    "Destination column index {} out of bounds (table has {} columns)",
                    m.destination_index,
                    dest.len()
                ))
            })?;
            validate_json_field(field, dest_meta)?;
            let kind = resolve_kind(field.data_type(), dest_meta).map_err(|e| {
                Error::UsageError(format!(
                    "Cannot map Arrow column '{}' ({:?}) to SQL column '{}' ({:?}): {}",
                    field.name(),
                    field.data_type(),
                    dest_meta.column_name,
                    dest_meta.sql_type,
                    e
                ))
            })?;
            let kind = match kind {
                // Tagged Arrow vectors are sent with their source base type and
                // SQL Server converts them; untagged ones use the destination's.
                ColumnPlanKind::Vector { base_type } => {
                    let incoming = arrow_vector_base_type(field)?.unwrap_or(base_type);
                    if incoming != base_type {
                        dest_meta.with_vector_bulk_input(
                            mssql_tds::datatypes::bulk_copy_metadata::VectorBulkInput::Native(
                                incoming,
                            ),
                        )?;
                    }
                    ColumnPlanKind::Vector {
                        base_type: incoming,
                    }
                }
                other => other,
            };
            Ok(ColumnPlan {
                source_index: m.source_index,
                destination_index: m.destination_index,
                kind,
            })
        })
        .collect()
}

/// Reject a batch whose mapped vector fields carry different
/// `mssql.vector.base_type` metadata than the schema the plans were built from.
/// Each vector column's incoming base type is declared once from that schema,
/// so a conflicting later batch would otherwise be encoded with the wrong type.
pub fn validate_batch_vector_metadata(
    planned: &Schema,
    batch: &Schema,
    plans: &[ColumnPlan],
) -> TdsResult<()> {
    for plan in plans {
        if !matches!(plan.kind, ColumnPlanKind::Vector { .. }) {
            continue;
        }
        let (Some(expected), Some(actual)) = (
            planned.fields().get(plan.source_index),
            batch.fields().get(plan.source_index),
        ) else {
            continue;
        };
        let (expected_type, actual_type) = (
            arrow_vector_base_type(expected)?,
            arrow_vector_base_type(actual)?,
        );
        if expected_type != actual_type {
            let describe = |base_type: Option<VectorBaseType>| match base_type {
                Some(VectorBaseType::Float32) => "'float32'",
                Some(VectorBaseType::Float16) => "'float16'",
                None => "no",
            };
            return Err(Error::UsageError(format!(
                "Arrow field '{}' has {} mssql.vector.base_type metadata in a later batch but \
                 {} in the first batch; all batches must use the same vector base type",
                actual.name(),
                describe(actual_type),
                describe(expected_type)
            )));
        }
    }
    Ok(())
}

fn validate_json_field(field: &Field, dest: &BulkCopyColumnMetadata) -> TdsResult<()> {
    if dest.sql_type != SqlDbType::Json {
        return Ok(());
    }
    let name = field.metadata().get("ARROW:extension:name");
    let metadata = field.metadata().get("ARROW:extension:metadata");
    if name.is_none() && metadata.is_none() {
        return Ok(());
    }
    // Canonical arrow.json metadata is empty or an object with optional future fields.
    // Only extension metadata is parsed here, never the document payload.
    let valid_metadata = metadata.is_none_or(|value| {
        value.is_empty()
            || serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(value).is_ok()
    });
    if name.is_none_or(|name| name != "arrow.json")
        || !matches!(
            field.data_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
        || !valid_metadata
    {
        return Err(Error::UsageError(format!(
            "Arrow JSON column '{}' has unsupported extension annotations; supply plain strings or canonical arrow.json string storage",
            field.name()
        )));
    }
    Ok(())
}

/// SQL base type declared by an Arrow vector field's `mssql.vector.base_type`
/// metadata, or `None` when the field is untagged.
fn arrow_vector_base_type(field: &arrow::datatypes::Field) -> TdsResult<Option<VectorBaseType>> {
    match field
        .metadata()
        .get("mssql.vector.base_type")
        .map(String::as_str)
    {
        None => Ok(None),
        Some("float32") => Ok(Some(VectorBaseType::Float32)),
        Some("float16") => Ok(Some(VectorBaseType::Float16)),
        Some(_) => Err(Error::UsageError(format!(
            "Arrow field '{}' has unsupported mssql.vector.base_type metadata; expected \
             'float32' or 'float16'",
            field.name()
        ))),
    }
}

pub(crate) fn validate_batch_schema(
    expected: &Schema,
    actual: &Schema,
    plans: &[ColumnPlan],
    dest: &[BulkCopyColumnMetadata],
) -> TdsResult<()> {
    for plan in plans {
        let expected_field = expected.fields().get(plan.source_index);
        let actual_field = actual.fields().get(plan.source_index);
        let (Some(expected_field), Some(actual_field)) = (expected_field, actual_field) else {
            return Err(Error::UsageError(format!(
                "Mapped Arrow source column {} is missing from batch schema",
                plan.source_index
            )));
        };
        if expected_field.name() != actual_field.name()
            || expected_field.data_type() != actual_field.data_type()
        {
            return Err(Error::UsageError(format!(
                "Mapped Arrow source column {} changed name or physical type between batches",
                plan.source_index
            )));
        }
        let dest_meta = dest.get(plan.destination_index).ok_or_else(|| {
            Error::UsageError("Mapped Arrow destination metadata is missing".into())
        })?;
        validate_json_field(actual_field, dest_meta)?;
    }
    Ok(())
}

fn resolve_kind(arrow_ty: &DataType, dest: &BulkCopyColumnMetadata) -> TdsResult<ColumnPlanKind> {
    use SqlDbType as S;

    let kind = match (arrow_ty, dest.sql_type) {
        (DataType::Null, _) => ColumnPlanKind::Null,
        (DataType::Boolean, S::Bit) => ColumnPlanKind::Bool,

        // Any integer Arrow type may target any integer SQL type; `narrow_int`
        // range-checks each cell at write time (A1: down-narrowing supported,
        // e.g. Int64 -> INT, rejecting out-of-range values).
        (DataType::Int8, S::TinyInt | S::SmallInt | S::Int | S::BigInt) => ColumnPlanKind::Int8,
        (DataType::Int16, S::TinyInt | S::SmallInt | S::Int | S::BigInt) => ColumnPlanKind::Int16,
        (DataType::Int32, S::TinyInt | S::SmallInt | S::Int | S::BigInt) => ColumnPlanKind::Int32,
        (DataType::Int64, S::TinyInt | S::SmallInt | S::Int | S::BigInt) => ColumnPlanKind::Int64,
        (DataType::UInt8, S::TinyInt | S::SmallInt | S::Int | S::BigInt) => ColumnPlanKind::UInt8,
        (DataType::UInt16, S::TinyInt | S::SmallInt | S::Int | S::BigInt) => ColumnPlanKind::UInt16,
        (DataType::UInt32, S::TinyInt | S::SmallInt | S::Int | S::BigInt) => ColumnPlanKind::UInt32,
        // UInt64 maps only to BigInt; the read path overflow-checks > i64::MAX (A2).
        (DataType::UInt64, S::BigInt) => ColumnPlanKind::UInt64,

        (DataType::Float32, S::Real | S::Float) => ColumnPlanKind::Float32,
        (DataType::Float64, S::Float) => ColumnPlanKind::Float64,
        (DataType::FixedSizeList(child, dimensions), S::Vector)
            if child.data_type() == &DataType::Float32 =>
        {
            if *dimensions <= 0 || *dimensions as usize != dest.vector_dimensions()? {
                return Err(Error::UsageError(
                    "Arrow vector dimensions do not match destination".into(),
                ));
            }
            ColumnPlanKind::Vector {
                base_type: VectorBaseType::try_from(dest.scale)?,
            }
        }

        (DataType::Utf8, S::NVarChar | S::NChar | S::NText) => ColumnPlanKind::Utf8Nvarchar,
        (DataType::Utf8, S::VarChar | S::Char | S::Text) => ColumnPlanKind::Utf8VarChar,
        (DataType::LargeUtf8, S::NVarChar | S::NChar | S::NText) => {
            ColumnPlanKind::LargeUtf8Nvarchar
        }
        (DataType::LargeUtf8, S::VarChar | S::Char | S::Text) => ColumnPlanKind::LargeUtf8VarChar,
        (DataType::Utf8View, S::NVarChar | S::NChar | S::NText) => ColumnPlanKind::Utf8ViewNvarchar,
        (DataType::Utf8View, S::VarChar | S::Char | S::Text) => ColumnPlanKind::Utf8ViewVarChar,

        (DataType::Binary, S::VarBinary | S::Binary | S::Image) => ColumnPlanKind::Binary,
        (DataType::LargeBinary, S::VarBinary | S::Binary | S::Image) => ColumnPlanKind::LargeBinary,
        (DataType::BinaryView, S::VarBinary | S::Binary | S::Image) => ColumnPlanKind::BinaryView,

        (DataType::Date32, S::Date) => ColumnPlanKind::Date32,
        (DataType::Date64, S::Date) => ColumnPlanKind::Date64,

        (DataType::Timestamp(unit, tz), S::DateTime2) if tz.is_none() => {
            ColumnPlanKind::TimestampDateTime2 {
                unit: *unit,
                scale: pick_timestamp_scale(dest.scale),
            }
        }
        (DataType::Timestamp(unit, tz), S::DateTimeOffset) if tz.is_some() => {
            ColumnPlanKind::TimestampDateTimeOffset {
                unit: *unit,
                scale: pick_timestamp_scale(dest.scale),
            }
        }
        // Tz-aware timestamp -> datetime2 would silently drop the timezone.
        // Reject it and steer the user to a datetimeoffset destination (C1).
        (DataType::Timestamp(_, Some(_)), S::DateTime2) => {
            return Err(Error::UsageError(
                "Cannot write a timezone-aware Arrow timestamp to a datetime2 column \
                 without dropping the timezone; use a datetimeoffset destination column instead"
                    .into(),
            ));
        }

        (DataType::Time32(unit @ (TimeUnit::Second | TimeUnit::Millisecond)), S::Time) => {
            ColumnPlanKind::Time {
                unit: *unit,
                scale: pick_timestamp_scale(dest.scale),
            }
        }
        (DataType::Time64(unit @ (TimeUnit::Microsecond | TimeUnit::Nanosecond)), S::Time) => {
            ColumnPlanKind::Time {
                unit: *unit,
                scale: pick_timestamp_scale(dest.scale),
            }
        }

        (DataType::Decimal128(_, s), S::Decimal | S::Numeric) => ColumnPlanKind::Decimal128 {
            scale: checked_decimal_scale(*s)?,
        },

        (DataType::FixedSizeBinary(16), S::UniqueIdentifier) => ColumnPlanKind::FixedBin16Uuid,
        // Arrow UTF-8 GUID text → uniqueidentifier. mssql-python's
        // cursor.arrow() reads a GUID column as a string, so this enables a
        // read-then-bulkload roundtrip; the binary FixedSizeBinary(16) form is
        // still accepted above.
        (DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View, S::UniqueIdentifier) => {
            ColumnPlanKind::Utf8Uuid
        }
        // Any-width fixed-size binary loads into BINARY/VARBINARY/IMAGE (the
        // extractor reads FixedSizeBinaryArray of any width; the server enforces
        // the column length), mirroring the variable-width binary arm above.
        (DataType::FixedSizeBinary(_), S::Binary | S::VarBinary | S::Image) => {
            ColumnPlanKind::Binary
        }

        // decimal128 → money / smallmoney (rescaled to ×10⁴ per cell).
        (DataType::Decimal128(_, s), S::Money) => ColumnPlanKind::Money {
            scale: checked_decimal_scale(*s)?,
        },
        (DataType::Decimal128(_, s), S::SmallMoney) => ColumnPlanKind::SmallMoney {
            scale: checked_decimal_scale(*s)?,
        },

        // tz-naive timestamp → legacy datetime / smalldatetime.
        (DataType::Timestamp(unit, tz), S::DateTime) if tz.is_none() => {
            ColumnPlanKind::DateTime { unit: *unit }
        }
        (DataType::Timestamp(unit, tz), S::SmallDateTime) if tz.is_none() => {
            ColumnPlanKind::SmallDateTime { unit: *unit }
        }
        // tz-aware → these legacy types would silently drop the timezone (C1).
        (DataType::Timestamp(_, Some(_)), S::DateTime | S::SmallDateTime) => {
            return Err(Error::UsageError(
                "Cannot write a timezone-aware Arrow timestamp to a datetime/smalldatetime \
                 column without dropping the timezone; use a datetimeoffset destination instead"
                    .into(),
            ));
        }

        // UTF-8 → xml / json (Arrow already guarantees valid UTF-8).
        (DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View, S::Xml) => ColumnPlanKind::Xml,
        (DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View, S::Json) => {
            ColumnPlanKind::Json
        }

        _ => {
            return Err(Error::UsageError(
                "type combination is not supported by the Arrow row-major writer".into(),
            ));
        }
    };
    Ok(kind)
}

/// TDS scale for a timestamp/time column: trust the destination column's
/// advertised scale (0..=7). SQL Server always reports it for
/// `time`/`datetime2`/`datetimeoffset`, so scale 0 is an explicit `TIME(0)` /
/// `DATETIME2(0)` / `DATETIMEOFFSET(0)`, never "unknown" — the Arrow `TimeUnit`
/// must not override it.
fn pick_timestamp_scale(dest_scale: u8) -> u8 {
    dest_scale.min(7)
}

/// Arrow decimal scale is an `i8` and may be negative per the Arrow spec (a
/// non-pyarrow producer can send it over the C data interface). SQL Server has
/// no negative-scale decimal, and `as u8` would wrap a negative value into a
/// large positive one, so reject it up front with a clear error.
fn checked_decimal_scale(scale: i8) -> TdsResult<u8> {
    if scale < 0 {
        return Err(Error::UsageError(format!(
            "Negative Arrow decimal scale ({scale}) is not supported"
        )));
    }
    Ok(scale as u8)
}

/// SQL Server rejects NaN / ±Infinity for real/float columns. Validate here so
/// the failure is a clear client-side error naming the column, before any rows
/// are written, instead of an opaque server-side error mid-stream.
fn check_finite(v: f64, dest: &BulkCopyColumnMetadata) -> TdsResult<()> {
    if !v.is_finite() {
        return Err(Error::UsageError(format!(
            "Non-finite float value ({v}) is not allowed in column '{}'",
            dest.column_name
        )));
    }
    Ok(())
}

impl ColumnPlan {
    /// Read one cell from the supplied arrow array. Honors the validity bitmap.
    pub fn extract_value(
        &self,
        arr: &dyn Array,
        row_idx: usize,
        dest: &BulkCopyColumnMetadata,
    ) -> TdsResult<ColumnValues> {
        if arr.is_null(row_idx) {
            if !dest.is_nullable {
                return Err(Error::UsageError(format!(
                    "Cannot insert NULL value into non-nullable column '{}'",
                    dest.column_name
                )));
            }
            return Ok(ColumnValues::Null);
        }

        match self.kind {
            ColumnPlanKind::Null => {
                if !dest.is_nullable {
                    return Err(Error::UsageError(format!(
                        "Cannot insert NULL value into non-nullable column '{}'",
                        dest.column_name
                    )));
                }
                Ok(ColumnValues::Null)
            }
            ColumnPlanKind::Bool => {
                let a = downcast::<BooleanArray>(arr)?;
                Ok(ColumnValues::Bit(a.value(row_idx)))
            }
            ColumnPlanKind::Int8 => {
                narrow_int(downcast::<Int8Array>(arr)?.value(row_idx) as i64, dest)
            }
            ColumnPlanKind::Int16 => {
                narrow_int(downcast::<Int16Array>(arr)?.value(row_idx) as i64, dest)
            }
            ColumnPlanKind::Int32 => {
                narrow_int(downcast::<Int32Array>(arr)?.value(row_idx) as i64, dest)
            }
            ColumnPlanKind::Int64 => narrow_int(downcast::<Int64Array>(arr)?.value(row_idx), dest),
            ColumnPlanKind::UInt8 => {
                narrow_int(downcast::<UInt8Array>(arr)?.value(row_idx) as i64, dest)
            }
            ColumnPlanKind::UInt16 => {
                narrow_int(downcast::<UInt16Array>(arr)?.value(row_idx) as i64, dest)
            }
            ColumnPlanKind::UInt32 => {
                narrow_int(downcast::<UInt32Array>(arr)?.value(row_idx) as i64, dest)
            }
            ColumnPlanKind::UInt64 => {
                let v = downcast::<UInt64Array>(arr)?.value(row_idx);
                if v > i64::MAX as u64 {
                    return Err(Error::UsageError(format!(
                        "Value {} out of range for BIGINT column '{}' (exceeds i64::MAX)",
                        v, dest.column_name
                    )));
                }
                narrow_int(v as i64, dest)
            }
            ColumnPlanKind::Float32 => {
                let v = downcast::<Float32Array>(arr)?.value(row_idx);
                check_finite(v as f64, dest)?;
                match dest.sql_type {
                    SqlDbType::Real => Ok(ColumnValues::Real(v)),
                    _ => Ok(ColumnValues::Float(v as f64)),
                }
            }
            ColumnPlanKind::Float64 => {
                let v = downcast::<Float64Array>(arr)?.value(row_idx);
                check_finite(v, dest)?;
                Ok(ColumnValues::Float(v))
            }
            ColumnPlanKind::Vector { base_type } => {
                let values = downcast::<FixedSizeListArray>(arr)?.value(row_idx);
                let values = downcast::<Float32Array>(values.as_ref())?;
                if values.null_count() != 0 {
                    return Err(Error::UsageError(
                        "Vector elements cannot be NULL; use a NULL parent vector instead".into(),
                    ));
                }
                Ok(ColumnValues::Vector(crate::vector::make_vector(
                    values.values().to_vec(),
                    base_type,
                )?))
            }
            ColumnPlanKind::Utf8Nvarchar | ColumnPlanKind::Utf8VarChar => {
                let s = downcast::<StringArray>(arr)?.value(row_idx).to_owned();
                Ok(ColumnValues::String(SqlString::from_utf8_string(s)))
            }
            ColumnPlanKind::LargeUtf8Nvarchar | ColumnPlanKind::LargeUtf8VarChar => {
                let s = downcast::<LargeStringArray>(arr)?.value(row_idx).to_owned();
                Ok(ColumnValues::String(SqlString::from_utf8_string(s)))
            }
            ColumnPlanKind::Utf8ViewNvarchar | ColumnPlanKind::Utf8ViewVarChar => {
                let s = downcast::<StringViewArray>(arr)?.value(row_idx).to_owned();
                Ok(ColumnValues::String(SqlString::from_utf8_string(s)))
            }
            ColumnPlanKind::Binary => {
                let bytes = if let Some(a) = arr.as_any().downcast_ref::<BinaryArray>() {
                    a.value(row_idx).to_vec()
                } else if let Some(a) = arr.as_any().downcast_ref::<FixedSizeBinaryArray>() {
                    a.value(row_idx).to_vec()
                } else {
                    return Err(downcast_err::<BinaryArray>(arr));
                };
                Ok(ColumnValues::Bytes(bytes))
            }
            ColumnPlanKind::LargeBinary => {
                let bytes = downcast::<LargeBinaryArray>(arr)?.value(row_idx).to_vec();
                Ok(ColumnValues::Bytes(bytes))
            }
            ColumnPlanKind::BinaryView => {
                let bytes = downcast::<BinaryViewArray>(arr)?.value(row_idx).to_vec();
                Ok(ColumnValues::Bytes(bytes))
            }
            ColumnPlanKind::Date32 => {
                let days = downcast::<Date32Array>(arr)?.value(row_idx);
                let sql_days = days
                    .checked_add(EPOCH_DAYS_FROM_YEAR_ONE)
                    .ok_or_else(|| Error::UsageError("Date32 value overflow".into()))?;
                if sql_days < 0 {
                    return Err(Error::UsageError(format!(
                        "Date {} is before 0001-01-01",
                        days
                    )));
                }
                Ok(ColumnValues::Date(SqlDate::create(sql_days as u32)?))
            }
            ColumnPlanKind::Date64 => {
                let ms = downcast::<Date64Array>(arr)?.value(row_idx);
                let days = ms.div_euclid(86_400_000) as i64;
                let sql_days = (days as i64) + EPOCH_DAYS_FROM_YEAR_ONE as i64;
                if !(0..=3_652_058).contains(&sql_days) {
                    return Err(Error::UsageError(format!(
                        "Date64 value {} ms out of SQL DATE range",
                        ms
                    )));
                }
                Ok(ColumnValues::Date(SqlDate::create(sql_days as u32)?))
            }
            ColumnPlanKind::TimestampDateTime2 { unit, scale } => {
                let ts = read_timestamp(arr, row_idx, unit)?;
                Ok(ColumnValues::DateTime2(timestamp_to_dt2(ts, scale)?))
            }
            ColumnPlanKind::TimestampDateTimeOffset { unit, scale } => {
                let ts = read_timestamp(arr, row_idx, unit)?;
                let dt2 = timestamp_to_dt2(ts, scale)?;
                Ok(ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: dt2,
                    offset: 0,
                }))
            }
            ColumnPlanKind::Time { unit, scale } => {
                let ticks = read_time_ticks(arr, row_idx, unit)?;
                Ok(ColumnValues::Time(SqlTime {
                    time_nanoseconds: ticks,
                    scale,
                }))
            }
            ColumnPlanKind::Decimal128 { scale } => {
                let raw = downcast::<Decimal128Array>(arr)?.value(row_idx);
                // Format the raw integer at the Arrow scale to get the true value,
                // then re-scale to the destination column's precision/scale (so
                // decimal128(10,2) -> DECIMAL(10,4) stores 123.4500, not 1.2345).
                let s = decimal128_to_string(raw, scale);
                let parts = DecimalParts::from_string_rounded(&s, dest.precision, dest.scale)?;
                Ok(match dest.sql_type {
                    SqlDbType::Numeric => ColumnValues::Numeric(parts),
                    _ => ColumnValues::Decimal(parts),
                })
            }
            ColumnPlanKind::FixedBin16Uuid => {
                let a = downcast::<FixedSizeBinaryArray>(arr)?;
                let bytes = a.value(row_idx);
                let mut buf = [0u8; 16];
                buf.copy_from_slice(bytes);
                Ok(ColumnValues::Uuid(Uuid::from_bytes(buf)))
            }
            ColumnPlanKind::Utf8Uuid => {
                let s = read_utf8(arr, row_idx)?;
                let parsed = Uuid::parse_str(s.trim()).map_err(|e| {
                    Error::UsageError(format!(
                        "Invalid GUID string '{s}' for column '{}': {e}",
                        dest.column_name
                    ))
                })?;
                Ok(ColumnValues::Uuid(parsed))
            }
            ColumnPlanKind::Money { scale } => {
                let raw = downcast::<Decimal128Array>(arr)?.value(row_idx);
                let money_val =
                    i64::try_from(rescale_decimal128(raw, scale, 4)?).map_err(|_| {
                        Error::UsageError(format!(
                            "Value out of range for MONEY column '{}'",
                            dest.column_name
                        ))
                    })?;
                Ok(ColumnValues::Money(SqlMoney {
                    lsb_part: (money_val & 0xFFFF_FFFF) as i32,
                    msb_part: (money_val >> 32) as i32,
                }))
            }
            ColumnPlanKind::SmallMoney { scale } => {
                let raw = downcast::<Decimal128Array>(arr)?.value(row_idx);
                let int_val = i32::try_from(rescale_decimal128(raw, scale, 4)?).map_err(|_| {
                    Error::UsageError(format!(
                        "Value out of range for SMALLMONEY column '{}'",
                        dest.column_name
                    ))
                })?;
                Ok(ColumnValues::SmallMoney(SqlSmallMoney { int_val }))
            }
            ColumnPlanKind::DateTime { unit } => {
                let ts = read_timestamp(arr, row_idx, unit)?;
                let (days, hour, minute, second, micro) = timestamp_to_1900_components(ts);
                let days = i32::try_from(days)
                    .map_err(|_| Error::UsageError("Timestamp out of DATETIME range".into()))?;
                let (final_days, time_ticks) =
                    crate::types::datetime_to_ticks(days, hour, minute, second, micro)?;
                Ok(ColumnValues::DateTime(SqlDateTime {
                    days: final_days,
                    time: time_ticks,
                }))
            }
            ColumnPlanKind::SmallDateTime { unit } => {
                let ts = read_timestamp(arr, row_idx, unit)?;
                let (days, hour, minute, second, _micro) = timestamp_to_1900_components(ts);
                if !(0..=65_535).contains(&days) {
                    return Err(Error::UsageError(format!(
                        "Timestamp out of SMALLDATETIME range (days since 1900 = {days}); \
                         valid 1900-01-01 to 2079-06-06"
                    )));
                }
                // SMALLDATETIME has minute precision; seconds >= 30 round up (matching
                // SQL Server client behavior), carrying into hour/day as needed.
                let (mut r_min, mut r_hour, mut r_days) = (minute as u16, hour as u16, days);
                if second >= 30 {
                    r_min += 1;
                    if r_min >= 60 {
                        r_min = 0;
                        r_hour += 1;
                        if r_hour >= 24 {
                            r_hour = 0;
                            r_days += 1;
                        }
                    }
                }
                if !(0..=65_535).contains(&r_days) {
                    return Err(Error::UsageError(
                        "Timestamp out of SMALLDATETIME range after minute rounding".into(),
                    ));
                }
                Ok(ColumnValues::SmallDateTime(SqlSmallDateTime {
                    days: r_days as u16,
                    time: r_hour * 60 + r_min,
                }))
            }
            ColumnPlanKind::Xml => {
                let s = read_utf8(arr, row_idx)?;
                Ok(ColumnValues::Xml(SqlXml::from(s.to_owned())))
            }
            ColumnPlanKind::Json => {
                let s = read_utf8(arr, row_idx)?;
                Ok(ColumnValues::Json(SqlJson {
                    bytes: s.as_bytes().to_vec(),
                }))
            }
        }
    }
}

fn downcast<T: 'static>(arr: &dyn Array) -> TdsResult<&T> {
    arr.as_any()
        .downcast_ref::<T>()
        .ok_or_else(|| downcast_err::<T>(arr))
}

fn downcast_err<T>(arr: &dyn Array) -> Error {
    Error::UsageError(format!(
        "Arrow array downcast failed: expected {}, got {:?}",
        std::any::type_name::<T>(),
        arr.data_type()
    ))
}

/// Days from 1900-01-01 to 1970-01-01 (UNIX epoch). Legacy `datetime`/
/// `smalldatetime` count days from 1900, while Arrow timestamps count from the
/// epoch.
const DAYS_1900_TO_EPOCH: i64 = 25_567;

/// Rescale a `decimal128` raw `i128` from `from_scale` to `to_scale`, rounding
/// half away from zero when reducing scale. Used by the money conversions —
/// pure integer math, no `String`/`Decimal` allocation per cell.
fn rescale_decimal128(raw: i128, from_scale: u8, to_scale: u8) -> TdsResult<i128> {
    use std::cmp::Ordering;
    match from_scale.cmp(&to_scale) {
        Ordering::Equal => Ok(raw),
        Ordering::Less => {
            let factor = 10i128
                .checked_pow((to_scale - from_scale) as u32)
                .ok_or_else(|| Error::UsageError("decimal scale overflow".into()))?;
            raw.checked_mul(factor)
                .ok_or_else(|| Error::UsageError("money value overflow".into()))
        }
        Ordering::Greater => {
            let div = 10i128
                .checked_pow((from_scale - to_scale) as u32)
                .ok_or_else(|| Error::UsageError("decimal scale overflow".into()))?;
            let half = div / 2;
            Ok(if raw >= 0 {
                (raw + half) / div
            } else {
                (raw - half) / div
            })
        }
    }
}

/// Split a 100-ns tick count since the UNIX epoch into (days since 1900, hour,
/// minute, second, microsecond) for the legacy datetime/smalldatetime path.
fn timestamp_to_1900_components(ticks_since_epoch: i64) -> (i64, u8, u8, u8, u32) {
    let ticks_per_day: i64 = (TICKS_PER_SECOND as i64) * 86_400;
    let days_since_epoch = ticks_since_epoch.div_euclid(ticks_per_day);
    let intra_day_ticks = ticks_since_epoch.rem_euclid(ticks_per_day);
    let days_since_1900 = days_since_epoch + DAYS_1900_TO_EPOCH;
    let total_us = (intra_day_ticks / 10) as u64; // 100-ns ticks -> microseconds
    let hour = (total_us / 3_600_000_000) as u8;
    let rem = total_us % 3_600_000_000;
    let minute = (rem / 60_000_000) as u8;
    let rem = rem % 60_000_000;
    let second = (rem / 1_000_000) as u8;
    let microsecond = (rem % 1_000_000) as u32;
    (days_since_1900, hour, minute, second, microsecond)
}

/// Read a UTF-8 string cell from any supported variable-width string array.
fn read_utf8(arr: &dyn Array, row_idx: usize) -> TdsResult<&str> {
    if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
        Ok(a.value(row_idx))
    } else if let Some(a) = arr.as_any().downcast_ref::<LargeStringArray>() {
        Ok(a.value(row_idx))
    } else if let Some(a) = arr.as_any().downcast_ref::<StringViewArray>() {
        Ok(a.value(row_idx))
    } else {
        Err(Error::UsageError(format!(
            "Arrow array downcast failed: expected a UTF-8 string array (utf8/large_utf8/utf8_view), got {:?}",
            arr.data_type()
        )))
    }
}

/// Read a timestamp value as 100-ns ticks since UNIX epoch.
///
/// Arrow stores timestamps as integers in the configured unit; we convert to
/// 100-ns ticks (the SQL Server `time`/`datetime2` precision) here so the
/// downstream split into days + intra-day ticks is unit-agnostic.
fn read_timestamp(arr: &dyn Array, row_idx: usize, unit: TimeUnit) -> TdsResult<i64> {
    let raw = match unit {
        TimeUnit::Second => downcast::<TimestampSecondArray>(arr)?.value(row_idx),
        TimeUnit::Millisecond => downcast::<TimestampMillisecondArray>(arr)?.value(row_idx),
        TimeUnit::Microsecond => downcast::<TimestampMicrosecondArray>(arr)?.value(row_idx),
        TimeUnit::Nanosecond => downcast::<TimestampNanosecondArray>(arr)?.value(row_idx),
    };
    let ticks = match unit {
        TimeUnit::Second => raw.checked_mul(TICKS_PER_SECOND as i64),
        TimeUnit::Millisecond => raw.checked_mul((TICKS_PER_SECOND / 1_000) as i64),
        TimeUnit::Microsecond => raw.checked_mul((TICKS_PER_SECOND / 1_000_000) as i64),
        // Floor (not truncate-toward-zero) so pre-epoch timestamps stay
        // consistent with the div_euclid used for the day/tick split below.
        TimeUnit::Nanosecond => Some(raw.div_euclid(100)),
    };
    ticks.ok_or_else(|| Error::UsageError("Timestamp overflow when scaling to 100-ns ticks".into()))
}

fn timestamp_to_dt2(ticks_since_epoch: i64, scale: u8) -> TdsResult<SqlDateTime2> {
    let ticks_per_day: i64 = (TICKS_PER_SECOND as i64) * 86_400;
    let days_since_epoch = ticks_since_epoch.div_euclid(ticks_per_day);
    let intra_day_ticks = ticks_since_epoch.rem_euclid(ticks_per_day);
    let sql_days = days_since_epoch + EPOCH_DAYS_FROM_YEAR_ONE as i64;
    if !(0..=3_652_058).contains(&sql_days) {
        return Err(Error::UsageError(format!(
            "Timestamp out of SQL DATETIME2 range: days_since_year_one={}",
            sql_days
        )));
    }
    Ok(SqlDateTime2 {
        days: sql_days as u32,
        time: SqlTime {
            time_nanoseconds: intra_day_ticks as u64,
            scale,
        },
    })
}

fn read_time_ticks(arr: &dyn Array, row_idx: usize, unit: TimeUnit) -> TdsResult<u64> {
    let ticks: i64 = match unit {
        TimeUnit::Second => {
            let v = downcast::<Time32SecondArray>(arr)?.value(row_idx) as i64;
            v * TICKS_PER_SECOND as i64
        }
        TimeUnit::Millisecond => {
            let v = downcast::<Time32MillisecondArray>(arr)?.value(row_idx) as i64;
            v * (TICKS_PER_SECOND / 1_000) as i64
        }
        TimeUnit::Microsecond => {
            let v = downcast::<Time64MicrosecondArray>(arr)?.value(row_idx);
            v * (TICKS_PER_SECOND / 1_000_000) as i64
        }
        TimeUnit::Nanosecond => downcast::<Time64NanosecondArray>(arr)?
            .value(row_idx)
            .div_euclid(100),
    };
    if ticks < 0 {
        return Err(Error::UsageError("Time value is negative".into()));
    }
    Ok(ticks as u64)
}

fn narrow_int(v: i64, dest: &BulkCopyColumnMetadata) -> TdsResult<ColumnValues> {
    match dest.sql_type {
        SqlDbType::TinyInt => {
            if !(0..=255).contains(&v) {
                return Err(Error::UsageError(format!(
                    "Value {} out of range for TINYINT column '{}'",
                    v, dest.column_name
                )));
            }
            Ok(ColumnValues::TinyInt(v as u8))
        }
        SqlDbType::SmallInt => {
            if !(i16::MIN as i64..=i16::MAX as i64).contains(&v) {
                return Err(Error::UsageError(format!(
                    "Value {} out of range for SMALLINT column '{}'",
                    v, dest.column_name
                )));
            }
            Ok(ColumnValues::SmallInt(v as i16))
        }
        SqlDbType::Int => {
            if !(i32::MIN as i64..=i32::MAX as i64).contains(&v) {
                return Err(Error::UsageError(format!(
                    "Value {} out of range for INT column '{}'",
                    v, dest.column_name
                )));
            }
            Ok(ColumnValues::Int(v as i32))
        }
        SqlDbType::BigInt => Ok(ColumnValues::BigInt(v)),
        _ => Err(Error::UsageError(format!(
            "Unsupported destination type {:?} for integer column '{}'",
            dest.sql_type, dest.column_name
        ))),
    }
}

/// Format a `decimal128` raw value at the given scale as a decimal string for
/// [`DecimalParts::from_string_rounded`].
fn decimal128_to_string(raw: i128, scale: u8) -> String {
    if scale == 0 {
        return raw.to_string();
    }
    let neg = raw < 0;
    let mag = if neg { raw.unsigned_abs() } else { raw as u128 };
    let s = mag.to_string();
    let scale = scale as usize;
    let (int_part, frac_part) = if s.len() > scale {
        let split = s.len() - scale;
        (&s[..split], &s[split..])
    } else {
        ("0", s.as_str())
    };
    // Left-pad fractional component to scale.
    let pad = scale.saturating_sub(frac_part.len());
    let mut out = String::with_capacity(neg as usize + int_part.len() + 1 + scale);
    if neg {
        out.push('-');
    }
    out.push_str(int_part);
    out.push('.');
    for _ in 0..pad {
        out.push('0');
    }
    out.push_str(frac_part);
    out
}

/// Adapter wrapping a `(batch, row_idx)` pair so the existing zero-copy
/// streaming path (`write_to_server_zerocopy`) can drive Arrow data through
/// the same trait it uses for tuple rows.
pub struct ArrowBatchRowAdapter {
    pub batch: Arc<RecordBatch>,
    pub row_idx: usize,
    pub plans: Arc<Vec<ColumnPlan>>,
    pub dest_metadata: Arc<Vec<BulkCopyColumnMetadata>>,
}

#[async_trait]
impl BulkLoadRow for ArrowBatchRowAdapter {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        for plan in self.plans.iter() {
            let arr = self.batch.column(plan.source_index).as_ref();
            let dest = &self.dest_metadata[plan.destination_index];
            let value = plan.extract_value(arr, self.row_idx, dest)?;
            writer.write_column_value(*column_index, &value).await?;
            *column_index += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::ArrayRef;
    use arrow::datatypes::{Field, Schema};
    use std::sync::Arc;

    fn meta(name: &str, ty: SqlDbType, nullable: bool) -> BulkCopyColumnMetadata {
        let mut m = BulkCopyColumnMetadata::new(name, ty, ty.to_tds_type());
        m.is_nullable = nullable;
        m
    }

    fn meta_decimal(name: &str, p: u8, s: u8) -> BulkCopyColumnMetadata {
        let mut m = meta(name, SqlDbType::Decimal, true);
        m.precision = p;
        m.scale = s;
        m
    }

    fn meta_dt2(name: &str, scale: u8) -> BulkCopyColumnMetadata {
        let mut m = meta(name, SqlDbType::DateTime2, true);
        m.scale = scale;
        m
    }

    fn one_col_plan(arrow_ty: DataType, dest: &BulkCopyColumnMetadata) -> ColumnPlan {
        let schema = Schema::new(vec![Field::new("c", arrow_ty, true)]);
        let mappings = vec![ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: dest.column_name.clone(),
            destination_type: dest.sql_type,
        }];
        let plans = build_column_plans(&schema, std::slice::from_ref(dest), &mappings).unwrap();
        plans.into_iter().next().unwrap()
    }

    fn vector_dest(base_type: VectorBaseType, dimensions: usize) -> BulkCopyColumnMetadata {
        use mssql_tds::datatypes::sqldatatypes::VECTOR_HEADER_SIZE;
        let mut dest = meta("v", SqlDbType::Vector, true);
        dest.scale = base_type as u8;
        dest.length = (VECTOR_HEADER_SIZE + dimensions * base_type.element_size_bytes()) as i32;
        dest
    }

    fn vector_plan(
        dest: &BulkCopyColumnMetadata,
        dimensions: i32,
        base_type_metadata: Option<&str>,
    ) -> TdsResult<ColumnPlan> {
        let mut field = Field::new(
            "v",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, false)),
                dimensions,
            ),
            true,
        );
        if let Some(value) = base_type_metadata {
            field = field.with_metadata([("mssql.vector.base_type".into(), value.into())].into());
        }
        let mappings = [ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: dest.column_name.clone(),
            destination_type: SqlDbType::Vector,
        }];
        build_column_plans(
            &Schema::new(vec![field]),
            std::slice::from_ref(dest),
            &mappings,
        )
        .map(|mut plans| plans.remove(0))
    }

    #[test]
    fn vector_plan_rejects_dimensions_over_tagged_source_limit() {
        let dest = vector_dest(VectorBaseType::Float16, 3000);
        assert!(vector_plan(&dest, 3000, Some("float16")).is_ok());
        assert!(matches!(
            vector_plan(&dest, 3000, Some("float32")),
            Err(Error::UsageError(message)) if message.contains("1998")
        ));
    }

    #[test]
    fn vector_source_base_type_comes_from_arrow_metadata() {
        // Tagged vectors declare their own base type and SQL Server converts them;
        // untagged ones take the destination's, like plain numeric lists.
        for dest_base in [VectorBaseType::Float32, VectorBaseType::Float16] {
            let dest = vector_dest(dest_base, 3);
            for (metadata, expected) in [
                (None, dest_base),
                (Some("float32"), VectorBaseType::Float32),
                (Some("float16"), VectorBaseType::Float16),
            ] {
                let plan = vector_plan(&dest, 3, metadata).unwrap();
                assert!(
                    matches!(plan.kind, ColumnPlanKind::Vector { base_type } if base_type == expected),
                    "{dest_base:?} destination, {metadata:?} metadata: {:?}",
                    plan.kind
                );
            }
            let error = vector_plan(&dest, 3, Some("float64")).unwrap_err();
            assert!(
                error.to_string().contains("mssql.vector.base_type"),
                "{error}"
            );
        }
    }

    #[test]
    fn later_batches_must_keep_vector_base_type_metadata() {
        let field = |tag: Option<&str>| {
            let field = Field::new(
                "v",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), 3),
                true,
            );
            match tag {
                Some(value) => {
                    field.with_metadata([("mssql.vector.base_type".into(), value.into())].into())
                }
                None => field,
            }
        };
        let schema = |tag| Schema::new(vec![Field::new("id", DataType::Int32, true), field(tag)]);
        let dest = vector_dest(VectorBaseType::Float16, 3);
        let mappings = [ResolvedColumnMapping {
            source_index: 1,
            destination_index: 0,
            destination_name: dest.column_name.clone(),
            destination_type: SqlDbType::Vector,
        }];
        for planned_tag in [None, Some("float16"), Some("float32")] {
            let planned = schema(planned_tag);
            let plans =
                build_column_plans(&planned, std::slice::from_ref(&dest), &mappings).unwrap();
            for batch_tag in [None, Some("float16"), Some("float32")] {
                let result = validate_batch_vector_metadata(&planned, &schema(batch_tag), &plans);
                if batch_tag == planned_tag {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err().to_string();
                    assert!(
                        error.contains("Arrow field 'v'") && error.contains("later batch"),
                        "{error}"
                    );
                }
            }
        }
        // Non-vector plans and unmapped fields are not checked.
        let int_dest = meta("id", SqlDbType::Int, true);
        let int_plans = build_column_plans(
            &schema(Some("float16")),
            std::slice::from_ref(&int_dest),
            &[ResolvedColumnMapping {
                source_index: 0,
                destination_index: 0,
                destination_name: "id".into(),
                destination_type: SqlDbType::Int,
            }],
        )
        .unwrap();
        validate_batch_vector_metadata(
            &schema(Some("float16")),
            &schema(Some("float32")),
            &int_plans,
        )
        .unwrap();
    }

    #[test]
    fn vector_float32_and_float16_values_and_nulls() {
        use arrow::datatypes::Float32Type;

        for (metadata, base_type) in [
            (Some("float32"), VectorBaseType::Float32),
            (Some("float16"), VectorBaseType::Float16),
        ] {
            // Values keep the source base type even for a destination of the other type.
            let dest = vector_dest(VectorBaseType::Float32, 3);
            let arr = FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(
                [
                    Some(vec![Some(0.1), Some(-0.0), Some(1.0)]),
                    None,
                    Some(vec![Some(4.0), Some(-5.5), Some(6.25)]),
                ],
                3,
            );
            let plan = vector_plan(&dest, 3, metadata).unwrap();
            let sliced = arr.slice(1, 2);
            assert_eq!(
                plan.extract_value(&sliced, 0, &dest).unwrap(),
                ColumnValues::Null
            );
            // A non-NULL row at a nonzero slice offset must read its own payload.
            for (array, row, expected) in [
                (&arr, 0, [0.1, -0.0, 1.0]),
                (&sliced, 1, [4.0, -5.5, 6.25]),
                (&arr.slice(2, 1), 0, [4.0, -5.5, 6.25]),
            ] {
                match plan.extract_value(array, row, &dest).unwrap() {
                    ColumnValues::Vector(v) => {
                        assert_eq!(v.base_type(), base_type);
                        // Float16 elements are held as f32 and narrowed only on serialization.
                        assert_eq!(v.as_f32().unwrap(), &expected);
                    }
                    other => panic!("expected Vector, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn vector_rejects_null_elements_and_out_of_range_values() {
        use arrow::datatypes::Float32Type;

        for (values, metadata) in [
            (vec![Some(1.0), None], None),
            (vec![Some(f32::NAN), Some(0.0)], None),
            (vec![Some(f32::INFINITY), Some(0.0)], None),
            // A float16-tagged source must hold finite float16 values.
            (vec![Some(65505.0), Some(0.0)], Some("float16")),
        ] {
            let dest = vector_dest(VectorBaseType::Float16, 2);
            let arr =
                FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>([Some(values)], 2);
            let plan = vector_plan(&dest, 2, metadata).unwrap();
            assert!(plan.extract_value(&arr, 0, &dest).is_err());
        }
    }

    #[test]
    fn vector_rejects_wrong_shape_and_element_type() {
        let dest = vector_dest(VectorBaseType::Float32, 3);
        for ty in [
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 2),
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float64, true)), 3),
            DataType::List(Arc::new(Field::new("item", DataType::Float32, true))),
        ] {
            assert!(resolve_kind(&ty, &dest).is_err());
        }
        assert!(vector_plan(&dest, 2, Some("float16")).is_err());
    }

    #[test]
    fn canonical_json_extension_uses_string_plan() {
        let mappings = [ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: "doc".into(),
            destination_type: SqlDbType::Json,
        }];
        let dest = [meta("doc", SqlDbType::Json, true)];
        for ty in [DataType::Utf8, DataType::LargeUtf8, DataType::Utf8View] {
            for metadata in [
                None,
                Some(""),
                Some("{}"),
                Some(" { } "),
                Some("{\"future\":1}"),
            ] {
                let mut annotations = std::collections::HashMap::from([(
                    "ARROW:extension:name".into(),
                    "arrow.json".into(),
                )]);
                if let Some(metadata) = metadata {
                    annotations.insert("ARROW:extension:metadata".into(), metadata.into());
                }
                let field = Field::new("doc", ty.clone(), true).with_metadata(annotations);
                let schema = Schema::new(vec![field]);
                let plans = build_column_plans(&schema, &dest, &mappings).unwrap();
                assert!(matches!(plans[0].kind, ColumnPlanKind::Json));
                validate_batch_schema(&schema, &schema, &plans, &dest).unwrap();
            }
        }
    }

    #[test]
    fn json_extension_rejects_invalid_storage_and_metadata() {
        let dest = meta("doc", SqlDbType::Json, true);
        for ty in [DataType::Null, DataType::Int32, DataType::Binary] {
            let field = Field::new("doc", ty, true)
                .with_metadata([("ARROW:extension:name".into(), "arrow.json".into())].into());
            assert!(validate_json_field(&field, &dest).is_err());
        }
        for value in ["bad", "null", "123", "[]", "\"\"", "{"] {
            let field = Field::new("doc", DataType::Utf8, true).with_metadata(
                [
                    ("ARROW:extension:name".into(), "arrow.json".into()),
                    ("ARROW:extension:metadata".into(), value.into()),
                ]
                .into(),
            );
            assert!(validate_json_field(&field, &dest).is_err(), "{value}");
        }
    }

    #[test]
    fn mapped_json_schema_checks_ignore_unmapped_fields_and_ordinary_metadata() {
        let dest = [meta("doc", SqlDbType::Json, true)];
        let mappings = [ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: "doc".into(),
            destination_type: SqlDbType::Json,
        }];
        for ty in [
            DataType::Utf8,
            DataType::LargeUtf8,
            DataType::Utf8View,
            DataType::Null,
        ] {
            let field = Field::new("doc", ty, true);
            let expected = Schema::new(vec![field.clone()]);
            let plans = build_column_plans(&expected, &dest, &mappings).unwrap();
            let ordinary = field
                .clone()
                .with_metadata([("application".into(), "text".into())].into());
            let hidden = Field::new("hidden", DataType::Utf8, true)
                .with_metadata([("ARROW:extension:name".into(), "unknown".into())].into());
            let actual = Schema::new(vec![ordinary, hidden]);
            validate_batch_schema(&expected, &actual, &plans, &dest).unwrap();
            for metadata in [
                [("ARROW:extension:name".into(), "unknown.extension".into())].into(),
                [("ARROW:extension:name".into(), "".into())].into(),
                [("ARROW:extension:metadata".into(), "malformed".into())].into(),
                [
                    ("ARROW:extension:name".into(), "arrow.json".into()),
                    ("ARROW:extension:metadata".into(), "malformed".into()),
                ]
                .into(),
            ] {
                let annotated = Schema::new(vec![field.clone().with_metadata(metadata)]);
                assert!(validate_batch_schema(&expected, &annotated, &plans, &dest).is_err());
            }
            for drift in [
                Schema::empty(),
                Schema::new(vec![Field::new("renamed", field.data_type().clone(), true)]),
                Schema::new(vec![Field::new("doc", DataType::Int32, true)]),
            ] {
                assert!(validate_batch_schema(&expected, &drift, &plans, &dest).is_err());
            }
        }
    }

    #[test]
    fn int32_not_null() {
        let dest = meta("id", SqlDbType::Int, false);
        let arr: ArrayRef = Arc::new(Int32Array::from(vec![Some(42)]));
        let plan = one_col_plan(DataType::Int32, &dest);
        assert_eq!(
            plan.extract_value(arr.as_ref(), 0, &dest).unwrap(),
            ColumnValues::Int(42)
        );
    }

    #[test]
    fn int32_null_in_nullable_dest() {
        let dest = meta("id", SqlDbType::Int, true);
        let arr: ArrayRef = Arc::new(Int32Array::from(vec![None]));
        let plan = one_col_plan(DataType::Int32, &dest);
        assert_eq!(
            plan.extract_value(arr.as_ref(), 0, &dest).unwrap(),
            ColumnValues::Null
        );
    }

    #[test]
    fn int32_null_in_non_nullable_dest_errors() {
        let dest = meta("id", SqlDbType::Int, false);
        let arr: ArrayRef = Arc::new(Int32Array::from(vec![None]));
        let plan = one_col_plan(DataType::Int32, &dest);
        assert!(plan.extract_value(arr.as_ref(), 0, &dest).is_err());
    }

    #[test]
    fn utf8_to_nvarchar() {
        let dest = meta("name", SqlDbType::NVarChar, true);
        let arr: ArrayRef = Arc::new(StringArray::from(vec![Some("hello")]));
        let plan = one_col_plan(DataType::Utf8, &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "hello"),
            other => panic!("expected String, got {:?}", other),
        }
    }

    #[test]
    fn int64_narrows_to_int_in_range() {
        // A1: Int64 source -> INT destination (pandas/pyarrow default int is i64).
        let dest = meta("id", SqlDbType::Int, false);
        let arr: ArrayRef = Arc::new(Int64Array::from(vec![Some(2_000_000_000_i64)]));
        let plan = one_col_plan(DataType::Int64, &dest);
        assert_eq!(
            plan.extract_value(arr.as_ref(), 0, &dest).unwrap(),
            ColumnValues::Int(2_000_000_000)
        );
    }

    #[test]
    fn int64_narrow_to_int_out_of_range_errors() {
        // A1: out-of-range value must be rejected, not silently wrapped/truncated.
        let dest = meta("id", SqlDbType::Int, false);
        let arr: ArrayRef = Arc::new(Int64Array::from(vec![Some(i32::MAX as i64 + 1)]));
        let plan = one_col_plan(DataType::Int64, &dest);
        let err = plan.extract_value(arr.as_ref(), 0, &dest).unwrap_err();
        assert!(format!("{err}").to_uppercase().contains("INT"));
    }

    #[test]
    fn int64_narrows_to_tinyint_and_smallint() {
        let dest_tiny = meta("b", SqlDbType::TinyInt, false);
        let arr: ArrayRef = Arc::new(Int64Array::from(vec![Some(200_i64)]));
        let plan = one_col_plan(DataType::Int64, &dest_tiny);
        assert_eq!(
            plan.extract_value(arr.as_ref(), 0, &dest_tiny).unwrap(),
            ColumnValues::TinyInt(200)
        );

        let dest_small = meta("s", SqlDbType::SmallInt, false);
        let arr: ArrayRef = Arc::new(Int64Array::from(vec![Some(-30000_i64)]));
        let plan = one_col_plan(DataType::Int64, &dest_small);
        assert_eq!(
            plan.extract_value(arr.as_ref(), 0, &dest_small).unwrap(),
            ColumnValues::SmallInt(-30000)
        );
    }

    #[test]
    fn int64_narrow_to_tinyint_out_of_range_errors() {
        let dest = meta("b", SqlDbType::TinyInt, false);
        let arr: ArrayRef = Arc::new(Int64Array::from(vec![Some(256_i64)]));
        let plan = one_col_plan(DataType::Int64, &dest);
        assert!(plan.extract_value(arr.as_ref(), 0, &dest).is_err());
    }

    #[test]
    fn uint64_to_bigint_in_range() {
        // A2: uint64 -> BIGINT for values within i64 range.
        let dest = meta("v", SqlDbType::BigInt, false);
        let arr: ArrayRef = Arc::new(UInt64Array::from(vec![Some(9_000_000_000_000_000_000_u64)]));
        let plan = one_col_plan(DataType::UInt64, &dest);
        assert_eq!(
            plan.extract_value(arr.as_ref(), 0, &dest).unwrap(),
            ColumnValues::BigInt(9_000_000_000_000_000_000_i64)
        );
    }

    #[test]
    fn uint64_overflow_i64_max_errors() {
        // A2: values above i64::MAX must be rejected, not wrapped negative.
        let dest = meta("v", SqlDbType::BigInt, false);
        let arr: ArrayRef = Arc::new(UInt64Array::from(vec![Some(u64::MAX)]));
        let plan = one_col_plan(DataType::UInt64, &dest);
        let err = plan.extract_value(arr.as_ref(), 0, &dest).unwrap_err();
        assert!(format!("{err}").to_uppercase().contains("BIGINT"));
    }

    #[test]
    fn float64() {
        let dest = meta("v", SqlDbType::Float, true);
        let arr: ArrayRef = Arc::new(Float64Array::from(vec![Some(3.5_f64)]));
        let plan = one_col_plan(DataType::Float64, &dest);
        assert_eq!(
            plan.extract_value(arr.as_ref(), 0, &dest).unwrap(),
            ColumnValues::Float(3.5)
        );
    }

    #[test]
    fn float64_non_finite_rejected() {
        // NaN / ±Infinity are invalid for SQL real/float; reject client-side
        // with a column-naming error instead of failing opaquely on the server.
        let dest = meta("v", SqlDbType::Float, true);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let arr: ArrayRef = Arc::new(Float64Array::from(vec![Some(bad)]));
            let plan = one_col_plan(DataType::Float64, &dest);
            let err = plan.extract_value(arr.as_ref(), 0, &dest).unwrap_err();
            assert!(
                format!("{err}").contains('v'),
                "expected column name, got {err}"
            );
        }
    }

    #[test]
    fn float32_infinity_rejected() {
        let dest = meta("r", SqlDbType::Real, true);
        let arr: ArrayRef = Arc::new(Float32Array::from(vec![Some(f32::INFINITY)]));
        let plan = one_col_plan(DataType::Float32, &dest);
        assert!(plan.extract_value(arr.as_ref(), 0, &dest).is_err());
    }

    #[test]
    fn decimal_negative_arrow_scale_rejected() {
        // Arrow decimal scale is i8 and may be negative; `as u8` would wrap it
        // into a huge positive scale. The planner must reject it up front.
        let dest = meta_decimal("d", 18, 2);
        let schema = Schema::new(vec![Field::new("c", DataType::Decimal128(18, -2), true)]);
        let mappings = vec![ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: dest.column_name.clone(),
            destination_type: dest.sql_type,
        }];
        let err = build_column_plans(&schema, std::slice::from_ref(&dest), &mappings).unwrap_err();
        assert!(format!("{err}").to_lowercase().contains("negative"));
    }

    #[test]
    fn utf8_guid_to_uniqueidentifier() {
        // mssql-python's cursor.arrow() reads a GUID column as text; accept it
        // so a read-then-bulkload roundtrip works.
        let dest = meta("g", SqlDbType::UniqueIdentifier, true);
        let guid = "58185e0d-3a91-44d8-bc46-7107217e0a6d";
        let arr: ArrayRef = Arc::new(StringArray::from(vec![Some(guid)]));
        let plan = one_col_plan(DataType::Utf8, &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Uuid(u) => assert_eq!(u.to_string(), guid),
            other => panic!("expected Uuid, got {:?}", other),
        }
    }

    #[test]
    fn utf8_invalid_guid_rejected() {
        let dest = meta("g", SqlDbType::UniqueIdentifier, true);
        let arr: ArrayRef = Arc::new(StringArray::from(vec![Some("not-a-guid")]));
        let plan = one_col_plan(DataType::Utf8, &dest);
        assert!(plan.extract_value(arr.as_ref(), 0, &dest).is_err());
    }

    #[test]
    fn bool_to_bit() {
        let dest = meta("b", SqlDbType::Bit, true);
        let arr: ArrayRef = Arc::new(BooleanArray::from(vec![Some(true)]));
        let plan = one_col_plan(DataType::Boolean, &dest);
        assert_eq!(
            plan.extract_value(arr.as_ref(), 0, &dest).unwrap(),
            ColumnValues::Bit(true)
        );
    }

    #[test]
    fn int8_and_int16_to_int() {
        let dest = meta("i", SqlDbType::Int, false);
        let a8: ArrayRef = Arc::new(Int8Array::from(vec![Some(-5_i8)]));
        assert_eq!(
            one_col_plan(DataType::Int8, &dest)
                .extract_value(a8.as_ref(), 0, &dest)
                .unwrap(),
            ColumnValues::Int(-5)
        );
        let a16: ArrayRef = Arc::new(Int16Array::from(vec![Some(1234_i16)]));
        assert_eq!(
            one_col_plan(DataType::Int16, &dest)
                .extract_value(a16.as_ref(), 0, &dest)
                .unwrap(),
            ColumnValues::Int(1234)
        );
    }

    #[test]
    fn uint8_16_32_to_int() {
        let dest = meta("i", SqlDbType::Int, false);
        let a8: ArrayRef = Arc::new(UInt8Array::from(vec![Some(200_u8)]));
        assert_eq!(
            one_col_plan(DataType::UInt8, &dest)
                .extract_value(a8.as_ref(), 0, &dest)
                .unwrap(),
            ColumnValues::Int(200)
        );
        let a16: ArrayRef = Arc::new(UInt16Array::from(vec![Some(40000_u16)]));
        assert_eq!(
            one_col_plan(DataType::UInt16, &dest)
                .extract_value(a16.as_ref(), 0, &dest)
                .unwrap(),
            ColumnValues::Int(40000)
        );
        let a32: ArrayRef = Arc::new(UInt32Array::from(vec![Some(3_000_000_u32)]));
        assert_eq!(
            one_col_plan(DataType::UInt32, &dest)
                .extract_value(a32.as_ref(), 0, &dest)
                .unwrap(),
            ColumnValues::Int(3_000_000)
        );
    }

    #[test]
    fn float32_to_real_and_float() {
        let a: ArrayRef = Arc::new(Float32Array::from(vec![Some(1.5_f32)]));
        let dest_real = meta("r", SqlDbType::Real, true);
        assert_eq!(
            one_col_plan(DataType::Float32, &dest_real)
                .extract_value(a.as_ref(), 0, &dest_real)
                .unwrap(),
            ColumnValues::Real(1.5)
        );
        let dest_float = meta("f", SqlDbType::Float, true);
        assert_eq!(
            one_col_plan(DataType::Float32, &dest_float)
                .extract_value(a.as_ref(), 0, &dest_float)
                .unwrap(),
            ColumnValues::Float(1.5)
        );
    }

    #[test]
    fn utf8_varchar_and_large_utf8_variants() {
        let a: ArrayRef = Arc::new(StringArray::from(vec![Some("abc")]));
        let dv = meta("v", SqlDbType::VarChar, true);
        match one_col_plan(DataType::Utf8, &dv)
            .extract_value(a.as_ref(), 0, &dv)
            .unwrap()
        {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "abc"),
            o => panic!("expected String, got {o:?}"),
        }

        let la: ArrayRef = Arc::new(LargeStringArray::from(vec![Some("h\u{e9}llo")]));
        let dn = meta("n", SqlDbType::NVarChar, true);
        match one_col_plan(DataType::LargeUtf8, &dn)
            .extract_value(la.as_ref(), 0, &dn)
            .unwrap()
        {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "h\u{e9}llo"),
            o => panic!("expected String, got {o:?}"),
        }
        let dlv = meta("lv", SqlDbType::VarChar, true);
        match one_col_plan(DataType::LargeUtf8, &dlv)
            .extract_value(la.as_ref(), 0, &dlv)
            .unwrap()
        {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "h\u{e9}llo"),
            o => panic!("expected String, got {o:?}"),
        }
    }

    #[test]
    fn utf8_view_varchar_and_nvarchar() {
        let external = "this value exceeds twelve bytes";
        let array: ArrayRef = Arc::new(StringViewArray::from(vec![
            Some("inline"),
            Some(external),
            None,
        ]));
        for sql_type in [SqlDbType::VarChar, SqlDbType::NVarChar] {
            let dest = meta("name", sql_type, true);
            let plan = one_col_plan(DataType::Utf8View, &dest);
            match plan.extract_value(array.as_ref(), 0, &dest).unwrap() {
                ColumnValues::String(value) => assert_eq!(value.to_utf8_string(), "inline"),
                other => panic!("expected String, got {other:?}"),
            }
            match plan.extract_value(array.as_ref(), 1, &dest).unwrap() {
                ColumnValues::String(value) => assert_eq!(value.to_utf8_string(), external),
                other => panic!("expected String, got {other:?}"),
            }
            assert_eq!(
                plan.extract_value(array.as_ref(), 2, &dest).unwrap(),
                ColumnValues::Null
            );
        }
    }

    #[test]
    fn utf8_view_special_text_destinations() {
        let guid = "58185e0d-3a91-44d8-bc46-7107217e0a6d";
        let guid_array: ArrayRef = Arc::new(StringViewArray::from(vec![Some(guid)]));
        let guid_dest = meta("guid", SqlDbType::UniqueIdentifier, true);
        let guid_value = one_col_plan(DataType::Utf8View, &guid_dest)
            .extract_value(guid_array.as_ref(), 0, &guid_dest)
            .unwrap();
        assert!(matches!(guid_value, ColumnValues::Uuid(_)));

        for (sql_type, text) in [(SqlDbType::Xml, "<r/>"), (SqlDbType::Json, "{\"a\":1}")] {
            let array: ArrayRef = Arc::new(StringViewArray::from(vec![Some(text)]));
            let dest = meta("document", sql_type, true);
            let value = one_col_plan(DataType::Utf8View, &dest)
                .extract_value(array.as_ref(), 0, &dest)
                .unwrap();
            match (sql_type, value) {
                (SqlDbType::Xml, ColumnValues::Xml(value)) => {
                    assert_eq!(value.as_string(), text)
                }
                (SqlDbType::Json, ColumnValues::Json(value)) => {
                    assert_eq!(value.bytes, text.as_bytes())
                }
                (_, other) => panic!("expected {sql_type:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn binary_and_large_binary() {
        let dest = meta("b", SqlDbType::VarBinary, true);
        let a: ArrayRef = Arc::new(BinaryArray::from(vec![Some(&b"\x01\x02\x03"[..])]));
        assert_eq!(
            one_col_plan(DataType::Binary, &dest)
                .extract_value(a.as_ref(), 0, &dest)
                .unwrap(),
            ColumnValues::Bytes(vec![1, 2, 3])
        );
        let la: ArrayRef = Arc::new(LargeBinaryArray::from(vec![Some(&b"\x0a\x0b"[..])]));
        assert_eq!(
            one_col_plan(DataType::LargeBinary, &dest)
                .extract_value(la.as_ref(), 0, &dest)
                .unwrap(),
            ColumnValues::Bytes(vec![10, 11])
        );

        let external = b"more than twelve bytes";
        let view: ArrayRef = Arc::new(BinaryViewArray::from(vec![
            Some(&b"\x0c\x0d"[..]),
            Some(&external[..]),
            None,
        ]));
        let plan = one_col_plan(DataType::BinaryView, &dest);
        assert_eq!(
            plan.extract_value(view.as_ref(), 0, &dest).unwrap(),
            ColumnValues::Bytes(vec![12, 13])
        );
        assert_eq!(
            plan.extract_value(view.as_ref(), 1, &dest).unwrap(),
            ColumnValues::Bytes(external.to_vec())
        );
        assert_eq!(
            plan.extract_value(view.as_ref(), 2, &dest).unwrap(),
            ColumnValues::Null
        );
    }

    #[test]
    fn date64_to_date() {
        let dest = meta("d", SqlDbType::Date, true);
        // 1 day past the epoch = 86_400_000 ms.
        let a: ArrayRef = Arc::new(Date64Array::from(vec![Some(86_400_000_i64)]));
        let v = one_col_plan(DataType::Date64, &dest)
            .extract_value(a.as_ref(), 0, &dest)
            .unwrap();
        assert!(matches!(v, ColumnValues::Date(_)));
    }

    #[test]
    fn fixed_size_binary16_to_uuid() {
        let dest = meta("g", SqlDbType::UniqueIdentifier, true);
        let a: ArrayRef =
            Arc::new(FixedSizeBinaryArray::try_from_iter(std::iter::once([7u8; 16])).unwrap());
        let v = one_col_plan(DataType::FixedSizeBinary(16), &dest)
            .extract_value(a.as_ref(), 0, &dest)
            .unwrap();
        assert!(matches!(v, ColumnValues::Uuid(_)));
    }

    #[test]
    fn null_arrow_type_yields_null() {
        use arrow::array::NullArray;
        let dest = meta("x", SqlDbType::Int, true);
        let plan = one_col_plan(DataType::Null, &dest);
        let a: ArrayRef = Arc::new(NullArray::new(1));
        assert_eq!(
            plan.extract_value(a.as_ref(), 0, &dest).unwrap(),
            ColumnValues::Null
        );
    }

    #[test]
    fn date32_epoch() {
        // 1970-01-01 → days_since_year_one = 719162 (matches Python date(1970,1,1).toordinal()-1)
        let dest = meta("d", SqlDbType::Date, true);
        let arr: ArrayRef = Arc::new(Date32Array::from(vec![Some(0)]));
        let plan = one_col_plan(DataType::Date32, &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Date(d) => assert_eq!(d.get_days(), 719_162),
            other => panic!("expected Date, got {:?}", other),
        }
    }

    #[test]
    fn timestamp_us_to_dt2_epoch() {
        let dest = meta_dt2("ts", 6);
        let arr: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![Some(0_i64)]));
        let plan = one_col_plan(DataType::Timestamp(TimeUnit::Microsecond, None), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::DateTime2(dt2) => {
                assert_eq!(dt2.days, 719_162);
                assert_eq!(dt2.time.time_nanoseconds, 0);
                assert_eq!(dt2.time.scale, 6);
            }
            other => panic!("expected DateTime2, got {:?}", other),
        }
    }

    #[test]
    fn timestamp_us_to_dt2_one_microsecond() {
        let dest = meta_dt2("ts", 6);
        let arr: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![Some(1_i64)]));
        let plan = one_col_plan(DataType::Timestamp(TimeUnit::Microsecond, None), &dest);
        let v = plan.extract_value(arr.as_ref(), 0, &dest).unwrap();
        match v {
            ColumnValues::DateTime2(dt2) => {
                // 1µs = 10 ticks at 100-ns precision
                assert_eq!(dt2.time.time_nanoseconds, 10);
            }
            other => panic!("expected DateTime2, got {:?}", other),
        }
    }

    #[test]
    fn timestamp_ns_pre_epoch_floors_to_100ns_tick() {
        // A nanosecond timestamp 150 ns before the UNIX epoch must floor to
        // -200 ns (2 ticks), not truncate toward zero to -100 ns (1 tick).
        // Regression for the div_euclid(100) fix in read_timestamp.
        let dest = meta_dt2("ts", 7);
        let arr: ArrayRef = Arc::new(TimestampNanosecondArray::from(vec![Some(-150_i64)]));
        let plan = one_col_plan(DataType::Timestamp(TimeUnit::Nanosecond, None), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::DateTime2(dt2) => {
                // 1969-12-31 23:59:59.9999998 -> day 719_161, 863_999_999_998 ticks.
                assert_eq!(dt2.days, 719_161);
                assert_eq!(dt2.time.time_nanoseconds, 863_999_999_998);
            }
            other => panic!("expected DateTime2, got {:?}", other),
        }
    }

    #[test]
    fn tz_aware_timestamp_to_datetime2_rejected() {
        // C1: a timezone-aware timestamp must not be silently coerced onto
        // datetime2; building the plan should fail and mention datetimeoffset.
        let dest = meta_dt2("ts", 6);
        let schema = Schema::new(vec![Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            true,
        )]);
        let mappings = vec![ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: dest.column_name.clone(),
            destination_type: dest.sql_type,
        }];
        let err = build_column_plans(&schema, std::slice::from_ref(&dest), &mappings).unwrap_err();
        assert!(format!("{err}").to_lowercase().contains("datetimeoffset"));
    }

    #[test]
    fn tz_aware_timestamp_to_datetimeoffset_ok() {
        // Complement to C1: the correct destination still works.
        let mut dest = meta("ts", SqlDbType::DateTimeOffset, true);
        dest.scale = 6;
        let arr: ArrayRef =
            Arc::new(TimestampMicrosecondArray::from(vec![Some(0_i64)]).with_timezone("UTC"));
        let plan = one_col_plan(
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            &dest,
        );
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::DateTimeOffset(dto) => {
                assert_eq!(dto.datetime2.days, 719_162);
                assert_eq!(dto.offset, 0);
            }
            other => panic!("expected DateTimeOffset, got {:?}", other),
        }
    }

    #[test]
    fn decimal128_basic() {
        let dest = meta_decimal("amt", 10, 2);
        let arr: ArrayRef = Arc::new(
            Decimal128Array::from(vec![Some(12345_i128)])
                .with_precision_and_scale(10, 2)
                .unwrap(),
        );
        let plan = one_col_plan(DataType::Decimal128(10, 2), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Decimal(d) => {
                assert_eq!(d.precision, 10);
                assert_eq!(d.scale, 2);
                assert_eq!(d.to_string(), "123.45");
            }
            other => panic!("expected Decimal, got {:?}", other),
        }
    }

    #[test]
    fn decimal128_negative() {
        let dest = meta_decimal("amt", 10, 2);
        let arr: ArrayRef = Arc::new(
            Decimal128Array::from(vec![Some(-100_i128)])
                .with_precision_and_scale(10, 2)
                .unwrap(),
        );
        let plan = one_col_plan(DataType::Decimal128(10, 2), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Decimal(d) => assert_eq!(d.to_string(), "-1.00"),
            other => panic!("expected Decimal, got {:?}", other),
        }
    }

    #[test]
    fn decimal128_rescales_to_dest_scale() {
        // Arrow decimal128(10,2)=123.45 into DECIMAL(10,4) must store 123.4500,
        // not 1.2345 (i.e. the destination scale wins, not the Arrow scale).
        let dest = meta_decimal("amt", 10, 4);
        let arr: ArrayRef = Arc::new(
            Decimal128Array::from(vec![Some(12345_i128)])
                .with_precision_and_scale(10, 2)
                .unwrap(),
        );
        let plan = one_col_plan(DataType::Decimal128(10, 2), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Decimal(d) => {
                assert_eq!(d.scale, 4);
                assert_eq!(d.to_string(), "123.4500");
            }
            other => panic!("expected Decimal, got {:?}", other),
        }
    }

    #[test]
    fn decimal128_to_numeric_returns_numeric_variant() {
        let mut dest = meta("n", SqlDbType::Numeric, true);
        dest.precision = 10;
        dest.scale = 2;
        let arr: ArrayRef = Arc::new(
            Decimal128Array::from(vec![Some(12345_i128)])
                .with_precision_and_scale(10, 2)
                .unwrap(),
        );
        let plan = one_col_plan(DataType::Decimal128(10, 2), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Numeric(d) => assert_eq!(d.to_string(), "123.45"),
            other => panic!("expected Numeric, got {:?}", other),
        }
    }

    #[test]
    fn decimal128_rounds_to_dest_scale_and_checks_carry() {
        for sql_type in [SqlDbType::Decimal, SqlDbType::Numeric] {
            let mut dest = meta("amt", sql_type, true);
            dest.precision = 5;
            dest.scale = 2;
            let arr: ArrayRef = Arc::new(
                Decimal128Array::from(vec![Some(123455), Some(-123455), Some(999995)])
                    .with_precision_and_scale(6, 3)
                    .unwrap(),
            );
            let plan = one_col_plan(DataType::Decimal128(6, 3), &dest);
            for (row, expected) in [(0, "123.46"), (1, "-123.46")] {
                let value = plan.extract_value(arr.as_ref(), row, &dest).unwrap();
                let parts = match value {
                    ColumnValues::Decimal(parts) if sql_type == SqlDbType::Decimal => parts,
                    ColumnValues::Numeric(parts) if sql_type == SqlDbType::Numeric => parts,
                    other => panic!("unexpected decimal value: {other:?}"),
                };
                assert_eq!(parts.to_string(), expected);
            }
            let error = plan.extract_value(arr.as_ref(), 2, &dest).unwrap_err();
            assert!(error.to_string().contains("exceeds target precision"));
        }
    }

    #[test]
    fn unsupported_combination_rejected() {
        let dest = meta("c", SqlDbType::Int, true);
        let schema = Schema::new(vec![Field::new("c", DataType::Utf8, true)]);
        let mappings = vec![ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: "c".into(),
            destination_type: SqlDbType::Int,
        }];
        let err = build_column_plans(&schema, std::slice::from_ref(&dest), &mappings).unwrap_err();
        assert!(format!("{err}").to_lowercase().contains("not supported"));
    }

    #[test]
    fn decimal_string_format_no_scale() {
        assert_eq!(decimal128_to_string(42, 0), "42");
    }

    #[test]
    fn decimal_string_format_pads() {
        assert_eq!(decimal128_to_string(5, 3), "0.005");
        assert_eq!(decimal128_to_string(-5, 3), "-0.005");
    }

    #[test]
    fn money_from_decimal128() {
        // 123.45 at scale 2 -> money scaled x10^4 = 1_234_500.
        let dest = meta("amt", SqlDbType::Money, false);
        let arr: ArrayRef = Arc::new(
            Decimal128Array::from(vec![Some(12345_i128)])
                .with_precision_and_scale(10, 2)
                .unwrap(),
        );
        let plan = one_col_plan(DataType::Decimal128(10, 2), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Money(m) => {
                let money_val = ((m.lsb_part as i64) & 0xFFFF_FFFF) | ((m.msb_part as i64) << 32);
                assert_eq!(money_val, 1_234_500);
            }
            other => panic!("expected Money, got {:?}", other),
        }
    }

    #[test]
    fn money_negative_and_high_scale_rounds() {
        // -1.23456 at scale 5 -> rounds to -1.2346 -> scaled -12346.
        let dest = meta("amt", SqlDbType::Money, false);
        let arr: ArrayRef = Arc::new(
            Decimal128Array::from(vec![Some(-123456_i128)])
                .with_precision_and_scale(10, 5)
                .unwrap(),
        );
        let plan = one_col_plan(DataType::Decimal128(10, 5), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Money(m) => {
                let money_val = ((m.lsb_part as i64) & 0xFFFF_FFFF) | ((m.msb_part as i64) << 32);
                assert_eq!(money_val, -12346);
            }
            other => panic!("expected Money, got {:?}", other),
        }
    }

    #[test]
    fn smallmoney_from_decimal128() {
        let dest = meta("amt", SqlDbType::SmallMoney, false);
        let arr: ArrayRef = Arc::new(
            Decimal128Array::from(vec![Some(12345_i128)])
                .with_precision_and_scale(10, 2)
                .unwrap(),
        );
        let plan = one_col_plan(DataType::Decimal128(10, 2), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::SmallMoney(m) => assert_eq!(m.int_val, 1_234_500),
            other => panic!("expected SmallMoney, got {:?}", other),
        }
    }

    #[test]
    fn smallmoney_overflow_errors() {
        // 300_000.0000 scaled x10^4 = 3_000_000_000 > i32::MAX -> reject.
        let dest = meta("amt", SqlDbType::SmallMoney, false);
        let arr: ArrayRef = Arc::new(
            Decimal128Array::from(vec![Some(3_000_000_000_i128)])
                .with_precision_and_scale(18, 4)
                .unwrap(),
        );
        let plan = one_col_plan(DataType::Decimal128(18, 4), &dest);
        let err = plan.extract_value(arr.as_ref(), 0, &dest).unwrap_err();
        assert!(format!("{err}").to_uppercase().contains("SMALLMONEY"));
    }

    #[test]
    fn datetime_epoch() {
        // 1970-01-01 00:00:00 -> days since 1900 = 25_567, time = 0.
        let dest = meta("ts", SqlDbType::DateTime, false);
        let arr: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![Some(0_i64)]));
        let plan = one_col_plan(DataType::Timestamp(TimeUnit::Microsecond, None), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::DateTime(dt) => {
                assert_eq!(dt.days, 25_567);
                assert_eq!(dt.time, 0);
            }
            other => panic!("expected DateTime, got {:?}", other),
        }
    }

    #[test]
    fn datetime_one_second() {
        // 1 second past epoch -> 300 (1/300s) ticks.
        let dest = meta("ts", SqlDbType::DateTime, false);
        let arr: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![Some(1_000_000_i64)]));
        let plan = one_col_plan(DataType::Timestamp(TimeUnit::Microsecond, None), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::DateTime(dt) => assert_eq!(dt.time, 300),
            other => panic!("expected DateTime, got {:?}", other),
        }
    }

    #[test]
    fn smalldatetime_rounds_seconds_up() {
        // 1970-01-01 00:00:45 -> 45s >= 30 rounds up to 00:01 (1 minute).
        let dest = meta("ts", SqlDbType::SmallDateTime, false);
        let arr: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![Some(45_000_000_i64)]));
        let plan = one_col_plan(DataType::Timestamp(TimeUnit::Microsecond, None), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::SmallDateTime(sdt) => {
                assert_eq!(sdt.days, 25_567);
                assert_eq!(sdt.time, 1);
            }
            other => panic!("expected SmallDateTime, got {:?}", other),
        }
    }

    #[test]
    fn tz_aware_timestamp_to_datetime_rejected() {
        // C1: tz-aware timestamp must not be silently coerced onto legacy datetime.
        let dest = meta("ts", SqlDbType::DateTime, true);
        let schema = Schema::new(vec![Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            true,
        )]);
        let mappings = vec![ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: dest.column_name.clone(),
            destination_type: dest.sql_type,
        }];
        let err = build_column_plans(&schema, std::slice::from_ref(&dest), &mappings).unwrap_err();
        assert!(format!("{err}").to_lowercase().contains("datetimeoffset"));
    }

    #[test]
    fn xml_from_utf8() {
        let dest = meta("x", SqlDbType::Xml, true);
        let arr: ArrayRef = Arc::new(StringArray::from(vec![Some("<r/>")]));
        let plan = one_col_plan(DataType::Utf8, &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Xml(x) => assert_eq!(x.as_string(), "<r/>"),
            other => panic!("expected Xml, got {:?}", other),
        }
    }

    #[test]
    fn json_from_utf8() {
        let dest = meta("j", SqlDbType::Json, true);
        let arr: ArrayRef = Arc::new(StringArray::from(vec![Some("{\"a\":1}")]));
        let plan = one_col_plan(DataType::Utf8, &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Json(j) => assert_eq!(j.bytes, b"{\"a\":1}"),
            other => panic!("expected Json, got {:?}", other),
        }
    }

    #[test]
    fn fixed_size_binary_non16_to_varbinary() {
        // A fixed-size binary of a width other than 16 must still map to
        // BINARY/VARBINARY (not be rejected by the planner).
        let dest = meta("b", SqlDbType::VarBinary, true);
        let arr: ArrayRef = Arc::new(
            FixedSizeBinaryArray::try_from_iter(vec![vec![1u8, 2, 3, 4]].into_iter()).unwrap(),
        );
        let plan = one_col_plan(DataType::FixedSizeBinary(4), &dest);
        match plan.extract_value(arr.as_ref(), 0, &dest).unwrap() {
            ColumnValues::Bytes(b) => assert_eq!(b, vec![1, 2, 3, 4]),
            other => panic!("expected Bytes, got {:?}", other),
        }
    }

    #[test]
    fn datetime2_scale_zero_preserved() {
        // DATETIME2(0): an explicit scale 0 must not be overridden by the Arrow unit.
        let dest = meta_dt2("ts", 0);
        let plan = one_col_plan(DataType::Timestamp(TimeUnit::Microsecond, None), &dest);
        match plan.kind {
            ColumnPlanKind::TimestampDateTime2 { scale, .. } => assert_eq!(scale, 0),
            other => panic!("expected TimestampDateTime2, got {:?}", other),
        }
    }

    #[test]
    fn time_scale_zero_preserved() {
        // TIME(0): an explicit scale 0 is preserved.
        let mut dest = meta("t", SqlDbType::Time, true);
        dest.scale = 0;
        let plan = one_col_plan(DataType::Time64(TimeUnit::Microsecond), &dest);
        match plan.kind {
            ColumnPlanKind::Time { scale, .. } => assert_eq!(scale, 0),
            other => panic!("expected Time, got {:?}", other),
        }
    }
}
