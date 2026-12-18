// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use mssql_tds::datatypes::sql_vector::{SqlVector, VectorData};
use mssql_tds::datatypes::sqldatatypes::{TdsDataType, VECTOR_HEADER_SIZE, VectorBaseType};
use mssql_tds::query::metadata::ColumnMetadata;

use crate::api::odbc_types::{
    SQL_C_BINARY, SQL_C_CHAR, SQL_C_SS_VECTOR, SQL_C_WCHAR, SqlLen, SqlPointer, SqlSmallInt,
    SqlSsVectorLayout,
};
use crate::api::sqlstate::{
    DiagMsg, ERR_MEMORY_ALLOCATION, ERR_RESTRICTED_DATA_TYPE, ERR_VECTOR_BASE_TYPE,
    ERR_VECTOR_BUFFER_SIZE, ERR_VECTOR_DATA_NULL, ERR_VECTOR_DIMENSION,
};
use crate::api::util::write_if_some;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VectorError {
    BufferSize,
    Dimension,
    BaseType,
    DataNull,
    MemoryAllocation,
}

impl VectorError {
    pub(crate) fn diag(self) -> DiagMsg {
        match self {
            Self::BufferSize => ERR_VECTOR_BUFFER_SIZE,
            Self::Dimension => ERR_VECTOR_DIMENSION,
            Self::BaseType => ERR_VECTOR_BASE_TYPE,
            Self::DataNull => ERR_VECTOR_DATA_NULL,
            Self::MemoryAllocation => ERR_MEMORY_ALLOCATION,
        }
    }
}

pub(crate) fn base_type(value: i32) -> Result<VectorBaseType, VectorError> {
    match value {
        0 => Ok(VectorBaseType::Float32),
        1 => Ok(VectorBaseType::Float16),
        _ => Err(VectorError::BaseType),
    }
}

pub(crate) fn buffer_size(dimensions: usize) -> usize {
    size_of::<SqlSsVectorLayout>() + dimensions * size_of::<f32>()
}

/// # Safety
/// `ptr` must be writable for a complete vector struct.
pub(crate) unsafe fn write_header(ptr: SqlPointer, header: SqlSsVectorLayout) {
    let ptr = ptr.cast::<SqlSsVectorLayout>();
    // SAFETY: field writes retain initialized padding for binary-buffer consumers.
    unsafe {
        std::ptr::write_bytes(ptr.cast::<u8>(), 0, size_of::<SqlSsVectorLayout>());
        (&raw mut (*ptr).dimensions).write_unaligned(header.dimensions);
        (&raw mut (*ptr).base_type).write_unaligned(header.base_type);
        (&raw mut (*ptr).data).write_unaligned(header.data);
    }
}

pub(crate) fn metadata_dimensions(meta: &ColumnMetadata) -> Option<usize> {
    let base = base_type(i32::from(meta.get_scale()?)).ok()?;
    let payload = meta.type_info.length.checked_sub(VECTOR_HEADER_SIZE)?;
    payload
        .is_multiple_of(base.element_size_bytes())
        .then_some(payload / base.element_size_bytes())
}

/// msodbcsql's checks for reading `meta` into `target_type`, made from the
/// column's metadata before any value is read, including non-variant NULLs:
/// `IsValidColumnConversion` (`sqlcresl.cpp:401-404`, `:513-521`) and
/// `VerifyUserVectorBufferSize` (`sqlcdata.cpp:520-528`, `sqlccurs.cpp:1643`).
/// `sql_variant` defers validation until its value is read (`sqlcresl.cpp:389-391`).
/// The size check compares against the column's wire size, which for FLOAT16
/// is smaller than the buffer the value needs; the value path checks that.
pub(crate) fn column_target_error(
    meta: &ColumnMetadata,
    target_type: SqlSmallInt,
    buffer_length: SqlLen,
) -> Option<DiagMsg> {
    if meta.data_type == TdsDataType::SsVariant {
        return None;
    }
    let is_vector = meta.data_type == TdsDataType::Vector;
    match target_type {
        SQL_C_CHAR | SQL_C_WCHAR if is_vector => Some(ERR_RESTRICTED_DATA_TYPE),
        SQL_C_SS_VECTOR if !is_vector => Some(ERR_RESTRICTED_DATA_TYPE),
        SQL_C_SS_VECTOR | SQL_C_BINARY if is_vector => {
            let payload = meta.type_info.length.saturating_sub(VECTOR_HEADER_SIZE);
            let required = size_of::<SqlSsVectorLayout>() + payload;
            (usize::try_from(buffer_length).unwrap_or(0) < required)
                .then_some(ERR_VECTOR_BUFFER_SIZE)
        }
        _ => None,
    }
}

/// msodbcsql validates every binding before reading a row (`sqlccurs.cpp:1453`),
/// so 07006 rejects the whole fetch. It checks a vector buffer's size per row
/// and stops delivery there (`sqlccurs.cpp:1643-1653`). Both test the bound
/// C type, so SQL_C_DEFAULT is checked per value instead.
pub(crate) fn first_undersized_column(
    columns: &[ColumnMetadata],
    bindings: &[crate::handles::stmt::ColumnBinding],
    default_columns: &[u16],
) -> Result<Option<usize>, DiagMsg> {
    let mut first = None;
    for binding in bindings {
        if default_columns.contains(&binding.column_number) {
            continue;
        }
        let column = usize::from(binding.column_number);
        let Some(meta) = columns.get(column.saturating_sub(1)) else {
            continue;
        };
        match column_target_error(meta, binding.target_type, binding.buffer_length) {
            Some(diagnostic) if diagnostic == ERR_RESTRICTED_DATA_TYPE => return Err(diagnostic),
            Some(_) => first = Some(first.map_or(column, |first: usize| first.min(column))),
            None => {}
        }
    }
    Ok(first)
}

#[cfg(test)]
pub(crate) fn vector_column(dimensions: usize, base: VectorBaseType) -> ColumnMetadata {
    use mssql_tds::datatypes::sqldatatypes::{TdsDataType, TypeInfo};
    let mut column = mssql_tds::test_client_support::int_columns(1).remove(0);
    column.data_type = TdsDataType::Vector;
    column.type_info = TypeInfo::var_len_scale(
        TdsDataType::Vector,
        VECTOR_HEADER_SIZE + dimensions * base.element_size_bytes(),
        match base {
            VectorBaseType::Float32 => 0,
            VectorBaseType::Float16 => 1,
        },
    )
    .unwrap();
    column
}

/// # Safety
/// `ptr` must address a readable vector struct and its data pointer must remain
/// readable for the declared dimensions. Neither buffer needs to be aligned.
pub(crate) unsafe fn read_header(
    ptr: SqlPointer,
    length: SqlLen,
) -> Result<SqlSsVectorLayout, VectorError> {
    if !usize::try_from(length).is_ok_and(|length| length >= size_of::<SqlSsVectorLayout>()) {
        return Err(VectorError::BufferSize);
    }
    if ptr.is_null() {
        return Err(VectorError::DataNull);
    }
    // SAFETY: the caller supplies a readable struct; the length check precedes the read.
    let header = unsafe { ptr.cast::<SqlSsVectorLayout>().read_unaligned() };
    let dimensions = usize::try_from(header.dimensions).map_err(|_| VectorError::Dimension)?;
    if dimensions == 0 {
        return Err(VectorError::Dimension);
    }
    let base = base_type(header.base_type)?;
    if dimensions > usize::from(base.max_dimensions()) {
        return Err(VectorError::Dimension);
    }
    if usize::try_from(length) != Ok(buffer_size(dimensions)) {
        return Err(VectorError::BufferSize);
    }
    if header.data.is_null() {
        return Err(VectorError::DataNull);
    }
    Ok(header)
}

/// An input's bound vector struct, once `BufferLength` agrees with the size it
/// needs (`sqlccmd.cpp:7745-7753`): the struct alone without an element
/// array, otherwise the struct plus its elements. msodbcsql records the
/// struct's dimension only past this check (`:7755`). `None` for any
/// mismatch, including a `BufferLength` too short to hold the struct, which is
/// refused before the struct is read.
///
/// # Safety
/// `ptr` must address a readable vector struct when `buffer_length` covers one.
pub(crate) unsafe fn read_sized_struct(
    ptr: SqlPointer,
    buffer_length: SqlLen,
) -> Option<SqlSsVectorLayout> {
    let length = usize::try_from(buffer_length).ok()?;
    if length < size_of::<SqlSsVectorLayout>() {
        return None;
    }
    // SAFETY: the caller supplies a readable struct; the length check precedes the read.
    let header = unsafe { ptr.cast::<SqlSsVectorLayout>().read_unaligned() };
    // A negative dimension with an element array never matches a size, so it
    // is a size mismatch (22027); without one it reaches the dimension check.
    let expected = if header.data.is_null() {
        Some(size_of::<SqlSsVectorLayout>())
    } else {
        usize::try_from(header.dimensions).ok().map(buffer_size)
    };
    (expected == Some(length)).then_some(header)
}

/// The shape msodbcsql takes from an input's bound vector struct before
/// converting it (`sqlccmd.cpp:7740-7773`), for a NULL and a value alike: the
/// struct's own dimension and base type, after [`read_sized_struct`]'s size
/// agreement (`22027`), then the dimension (`22028`) and base type (`22029`).
/// An unknown base type reports `22029`; msodbcsql's element size is `-1`
/// there (`sqlcfunc.cpp:3627-3638`), so its size check usually fails first
/// and it reports `22027` (measured with 18.07.0001).
///
/// # Safety
/// `ptr` must address a readable vector struct when `buffer_length` covers one.
pub(crate) unsafe fn read_struct_shape(
    ptr: SqlPointer,
    buffer_length: SqlLen,
) -> Result<(u16, VectorBaseType), VectorError> {
    let header = unsafe { read_sized_struct(ptr, buffer_length) }.ok_or(VectorError::BufferSize)?;
    let dimensions = usize::try_from(header.dimensions).map_err(|_| VectorError::Dimension)?;
    if dimensions == 0 {
        return Err(VectorError::Dimension);
    }
    let base = base_type(header.base_type)?;
    if dimensions > usize::from(base.max_dimensions()) {
        return Err(VectorError::Dimension);
    }
    Ok((header.dimensions as u16, base))
}

/// # Safety
/// The struct and its external element array must be readable through this call.
pub(crate) unsafe fn read(ptr: SqlPointer, length: SqlLen) -> Result<SqlVector, VectorError> {
    let header = unsafe { read_header(ptr, length) }?;
    let dimensions = header.dimensions as usize;
    let base = base_type(header.base_type)?;
    let mut values = Vec::new();
    values
        .try_reserve_exact(dimensions)
        .map_err(|_| VectorError::MemoryAllocation)?;
    for index in 0..dimensions {
        // SAFETY: the ODBC input contract retains the external array through execution.
        values.push(unsafe { header.data.add(index).read_unaligned() });
    }
    Ok(SqlVector {
        base_type: base,
        data: match base {
            VectorBaseType::Float32 => VectorData::Float32(values),
            VectorBaseType::Float16 => VectorData::Float16(values),
        },
    })
}

/// # Safety
/// `ptr` must address a writable vector struct. For SQL_C_BINARY it must have
/// `length` writable bytes; otherwise its data pointer must address enough
/// writable float32 elements. The indicator is null or writable for one SQLLEN.
pub(crate) unsafe fn write(
    value: &SqlVector,
    target_type: i16,
    ptr: SqlPointer,
    length: SqlLen,
    indicator: *mut SqlLen,
) -> Result<(), VectorError> {
    let values = match &value.data {
        VectorData::Float32(values) | VectorData::Float16(values) => values,
    };
    let needed = buffer_size(values.len());
    if !usize::try_from(length).is_ok_and(|length| length >= needed) {
        return Err(VectorError::BufferSize);
    }
    if ptr.is_null() {
        return Err(VectorError::DataNull);
    }
    let data = if target_type == SQL_C_BINARY {
        // SAFETY: the capacity check includes both struct and contiguous float array.
        unsafe {
            ptr.cast::<u8>()
                .add(size_of::<SqlSsVectorLayout>())
                .cast::<f32>()
        }
    } else {
        // SAFETY: only the external-array pointer is initialized on native output.
        unsafe { (&raw const (*ptr.cast::<SqlSsVectorLayout>()).data).read_unaligned() }
    };
    if data.is_null() {
        return Err(VectorError::DataNull);
    }
    let dimensions = i16::try_from(values.len()).map_err(|_| VectorError::Dimension)?;
    // SAFETY: the application retains both buffers; unaligned writes support packed rows.
    unsafe {
        for (index, value) in values.iter().enumerate() {
            data.add(index).write_unaligned(*value);
        }
        write_header(
            ptr,
            SqlSsVectorLayout {
                dimensions,
                base_type: match value.base_type {
                    VectorBaseType::Float32 => 0,
                    VectorBaseType::Float16 => 1,
                },
                data,
            },
        );
        write_if_some(
            indicator,
            SqlLen::try_from(needed).map_err(|_| VectorError::BufferSize)?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::SQL_C_SS_VECTOR;

    #[test]
    fn vector_fetch_checks_conversion_before_capacity_and_skips_default_targets() {
        use crate::api::odbc_types::{SQL_C_DEFAULT, SQL_C_SS_VECTOR};
        use crate::handles::stmt::ColumnBinding;

        let columns = vec![
            vector_column(3, VectorBaseType::Float32),
            vector_column(3, VectorBaseType::Float16),
        ];
        let binding = |column_number, target_type, buffer_length| ColumnBinding {
            column_number,
            target_type,
            target_value_ptr: std::ptr::null_mut(),
            buffer_length,
            strlen_or_ind_ptr: std::ptr::null_mut(),
            octet_length_ptr: std::ptr::null_mut(),
        };
        let mut bindings = [
            binding(2, SQL_C_SS_VECTOR, 0),
            binding(1, SQL_C_SS_VECTOR, 0),
        ];
        assert_eq!(
            first_undersized_column(&columns, &bindings, &[]),
            Ok(Some(1))
        );
        bindings[1].target_type = SQL_C_CHAR;
        assert_eq!(
            first_undersized_column(&columns, &bindings, &[]),
            Err(ERR_RESTRICTED_DATA_TYPE)
        );
        assert_eq!(
            first_undersized_column(&columns, &bindings, &[1]),
            Ok(Some(2))
        );
        bindings[1].target_type = SQL_C_DEFAULT;
        assert_eq!(
            first_undersized_column(&columns, &bindings, &[1, 2]),
            Ok(None)
        );
        bindings[0].target_type = SQL_C_SS_VECTOR;
        bindings[0].buffer_length = buffer_size(3) as SqlLen;
        assert_eq!(first_undersized_column(&columns, &bindings, &[1]), Ok(None));
    }

    #[test]
    fn vector_input_preserves_source_base_type_and_unaligned_elements() {
        let mut bytes = [0u8; 13];
        let data = unsafe { bytes.as_mut_ptr().add(1).cast::<f32>() };
        for (index, value) in [1.0f32, -2.0, 3.5].iter().enumerate() {
            unsafe { data.add(index).write_unaligned(*value) };
        }
        for subtype in [0, 1] {
            let mut header = SqlSsVectorLayout {
                dimensions: 3,
                base_type: subtype,
                data,
            };
            let value =
                unsafe { read((&raw mut header).cast(), buffer_size(3) as SqlLen) }.unwrap();
            assert_eq!(value.as_f32(), Some(&[1.0, -2.0, 3.5][..]));
            assert_eq!(value.base_type, base_type(subtype).unwrap());
        }
    }

    #[test]
    fn vector_output_supports_external_and_contiguous_buffers() {
        let value = SqlVector::try_from_f16(vec![1.0, -2.0, 3.5]).unwrap();
        let mut elements = [0.0f32; 3];
        let mut header = SqlSsVectorLayout {
            dimensions: 0,
            base_type: 0,
            data: elements.as_mut_ptr(),
        };
        let mut indicator = -1;
        unsafe {
            write(
                &value,
                SQL_C_SS_VECTOR,
                (&raw mut header).cast(),
                buffer_size(3) as SqlLen,
                &raw mut indicator,
            )
        }
        .unwrap();
        assert_eq!(elements, [1.0, -2.0, 3.5]);
        assert_eq!(header.dimensions, 3);
        assert_eq!(header.base_type, 1);
        assert_eq!(indicator, buffer_size(3) as SqlLen);

        let mut bytes = vec![0u8; buffer_size(3) + 1];
        let ptr = unsafe { bytes.as_mut_ptr().add(1) }.cast();
        unsafe {
            write(
                &value,
                SQL_C_BINARY,
                ptr,
                buffer_size(3) as SqlLen,
                &raw mut indicator,
            )
        }
        .unwrap();
        let result = unsafe { read(ptr, indicator) }.unwrap();
        assert_eq!(result, value);
    }

    #[test]
    fn vector_input_validates_base_type_dimension_and_capacity_boundaries() {
        for subtype in [0, 1] {
            let base = base_type(subtype).unwrap();
            let dimensions = usize::from(base.max_dimensions());
            let mut values = vec![1.0f32; dimensions];
            let mut header = SqlSsVectorLayout {
                dimensions: dimensions as i16,
                base_type: subtype,
                data: values.as_mut_ptr(),
            };
            let length = buffer_size(dimensions) as SqlLen;
            assert_eq!(
                unsafe { read((&raw mut header).cast(), length) }
                    .unwrap()
                    .dimension_count(),
                base.max_dimensions()
            );
            header.dimensions += 1;
            assert!(matches!(
                unsafe { read_header((&raw mut header).cast(), length) },
                Err(VectorError::Dimension)
            ));
            header.dimensions = 0;
            assert!(matches!(
                unsafe { read_header((&raw mut header).cast(), length) },
                Err(VectorError::Dimension)
            ));
            header.dimensions = 1;
            header.base_type = 2;
            assert!(matches!(
                unsafe { read_header((&raw mut header).cast(), length) },
                Err(VectorError::BaseType)
            ));
            header.base_type = subtype;
            assert!(matches!(
                unsafe { read_header((&raw mut header).cast(), length) },
                Err(VectorError::BufferSize)
            ));
            header.data = std::ptr::null_mut();
            assert!(matches!(
                unsafe { read_header((&raw mut header).cast(), buffer_size(1) as SqlLen) },
                Err(VectorError::DataNull)
            ));
        }
    }

    #[test]
    fn vector_invalid_buffers_do_not_write_partial_results() {
        let value = SqlVector::try_from_f32(vec![1.0, 2.0]).unwrap();
        let mut elements = [99.0f32; 2];
        let mut header = SqlSsVectorLayout {
            dimensions: 0,
            base_type: 0,
            data: elements.as_mut_ptr(),
        };
        let mut indicator = -1;
        let err = unsafe {
            write(
                &value,
                SQL_C_SS_VECTOR,
                (&raw mut header).cast(),
                buffer_size(1) as SqlLen,
                &raw mut indicator,
            )
        }
        .unwrap_err();
        assert_eq!(err, VectorError::BufferSize);
        assert_eq!(elements, [99.0, 99.0]);
        assert_eq!(indicator, -1);
        header.data = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                write(
                    &value,
                    SQL_C_SS_VECTOR,
                    (&raw mut header).cast(),
                    buffer_size(2) as SqlLen,
                    &raw mut indicator,
                )
            },
            Err(VectorError::DataNull)
        );
    }
}
