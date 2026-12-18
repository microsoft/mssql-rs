// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of `SQLSetDescFieldW`.
//!
//! Field validity per descriptor kind is decided once, in
//! [`crate::handles::desc::classify_field`], shared with `SQLGetDescFieldW`.
//! This module owns only the set-direction concerns: the IRD-is-read-only
//! gate, growing the record plex on demand, type/concise-type/interval-code
//! coupling, and `SQL_C_NUMERIC` precision/scale validation.
//!
//! Scalar values arrive pointer-encoded (`Value` holds the number itself,
//! not its address) — the same convention this crate already uses for
//! `SQLSetStmtAttrW` (`set_stmt_attr.rs`) and confirmed against msodbcsql's
//! `SetADHeaderField` (`(SIZE_T)Value`, `sqlcdesc.cpp:4129-4149`).
//!
//! Like `SQLBindCol`, a write to an ARD that a fetch is reading through fails
//! with HY010; see [`DescHandle::update_definition`].

use std::mem::size_of;
use std::sync::Arc;

use tracing::{debug, error};

use crate::api::odbc_types::{
    SQL_C_DEFAULT, SQL_C_NUMERIC, SQL_CA_SS_CATALOG_NAME, SQL_CA_SS_SCHEMA_NAME,
    SQL_CA_SS_TYPE_NAME, SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME, SQL_CA_SS_UDT_CATALOG_NAME,
    SQL_CA_SS_UDT_SCHEMA_NAME, SQL_CA_SS_UDT_TYPE_NAME, SQL_CA_SS_VECTOR_DIMENSION, SQL_CODE_DATE,
    SQL_CODE_TIME, SQL_CODE_TIMESTAMP, SQL_DATETIME, SQL_DECIMAL, SQL_DESC_ARRAY_SIZE,
    SQL_DESC_ARRAY_STATUS_PTR, SQL_DESC_BIND_OFFSET_PTR, SQL_DESC_BIND_TYPE, SQL_DESC_CONCISE_TYPE,
    SQL_DESC_COUNT, SQL_DESC_DATA_PTR, SQL_DESC_DATETIME_INTERVAL_CODE, SQL_DESC_INDICATOR_PTR,
    SQL_DESC_LENGTH, SQL_DESC_NAME, SQL_DESC_OCTET_LENGTH, SQL_DESC_OCTET_LENGTH_PTR,
    SQL_DESC_PARAMETER_TYPE, SQL_DESC_PRECISION, SQL_DESC_ROWS_PROCESSED_PTR, SQL_DESC_SCALE,
    SQL_DESC_TYPE, SQL_DESC_UNNAMED, SQL_ERROR, SQL_INVALID_HANDLE, SQL_NTS, SQL_PARAM_INPUT,
    SQL_PARAM_INPUT_OUTPUT, SQL_PARAM_OUTPUT, SQL_PREC_NUMERIC, SQL_SS_VECTOR, SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO, SQL_TYPE_DATE, SQL_TYPE_TIME, SQL_TYPE_TIMESTAMP, SQL_UNNAMED,
    SqlHandle, SqlInteger, SqlLen, SqlPointer, SqlReturn, SqlSmallInt, SqlULen, SqlUSmallInt,
    SqlWChar,
};
use crate::api::sqlstate::{
    ERR_CANNOT_MODIFY_IRD, ERR_FUNCTION_SEQUENCE, ERR_INCONSISTENT_DESCRIPTOR_INFO,
    ERR_INVALID_ATTRIBUTE_IDENTIFIER, ERR_INVALID_ATTRIBUTE_VALUE, ERR_INVALID_C_DATA_TYPE,
    ERR_INVALID_DESCRIPTOR_FIELD, ERR_INVALID_DESCRIPTOR_INDEX, ERR_INVALID_NULL_POINTER,
    ERR_INVALID_PARAMETER_TYPE, ERR_INVALID_PRECISION_OR_SCALE, ERR_INVALID_SQL_DATA_TYPE,
    ERR_INVALID_STRING_OR_BUFFER_LENGTH, ERR_OPTIONAL_FEATURE_NOT_IMPLEMENTED,
    ERR_PARAM_STRING_TRUNCATION, ERR_VECTOR_BUFFER_SIZE, WARN_ARRAY_SIZE_CHANGED, post_diag,
};
use crate::api::type_rules::{
    SqlTypeSupport, canonical_c_type, classify_parameter_sql_type, is_valid_c_type,
    parameter_size_is_precision, resolve_default_c_type,
};
use crate::api::util::read_utf16;
use crate::error::{free_errors, post_sql_error};
use crate::handles::desc::{DescKind, DescRecord, DescState, FieldScope, classify_field};
use crate::handles::{DescHandle, HandleType, OdbcVersion, handle_from_raw};

/// Implementation of [`SQLSetDescFieldW`](super::exports::SQLSetDescFieldW).
///
/// # Safety
/// `descriptor_handle` must be null or point to a live `DescHandle`. For a
/// character field, `value_ptr` must be readable for `buffer_length` bytes or
/// through a NUL terminator when `buffer_length` is `SQL_NTS`. For a pointer
/// field, its value is stored and must remain valid while it is bound.
pub(crate) unsafe fn sql_set_desc_field_w(
    descriptor_handle: SqlHandle,
    record_number: SqlSmallInt,
    field_identifier: SqlSmallInt,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLSetDescFieldW",
        descriptor_handle,
        debug!(
            ?descriptor_handle,
            record_number,
            field_identifier,
            ?value_ptr,
            buffer_length,
            "SQLSetDescFieldW called",
        ),
        unsafe {
            sql_set_desc_field_w_impl(
                descriptor_handle,
                record_number,
                field_identifier,
                value_ptr,
                buffer_length,
            )
        }
    )
}

/// # Safety
/// `descriptor_handle` must be null or point to a live `DescHandle`. For a
/// character field, `value_ptr` must be readable for `buffer_length` bytes or
/// through a NUL terminator when `buffer_length` is `SQL_NTS`. For a pointer
/// field, its value is stored and must remain valid while it is bound.
unsafe fn sql_set_desc_field_w_impl(
    descriptor_handle: SqlHandle,
    record_number: SqlSmallInt,
    field_identifier: SqlSmallInt,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> SqlReturn {
    if descriptor_handle.is_null() {
        error!("SQLSetDescFieldW: descriptor_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let desc = unsafe { handle_from_raw::<DescHandle>(descriptor_handle) };
    debug_assert_eq!(
        desc.object_type,
        HandleType::Desc,
        "SQLSetDescFieldW: handle is not a DESC"
    );

    sql_set_desc_field_w_safe(
        desc,
        record_number,
        field_identifier,
        value_ptr,
        buffer_length,
    )
}

fn sql_set_desc_field_w_safe(
    desc: &DescHandle,
    record_number: SqlSmallInt,
    field_identifier: SqlSmallInt,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> SqlReturn {
    if let Some(result) = set_focused_tvp_header_field(
        desc,
        record_number,
        field_identifier,
        value_ptr,
        buffer_length,
    ) {
        return result;
    }

    if desc.kind == DescKind::ImpParam
        && matches!(SqlUSmallInt::try_from(field_identifier), Ok(SQL_DESC_NAME))
    {
        match desc.focused_tvp_record_count() {
            Ok(Some(_)) => {
                match desc.readers_through(false, true) {
                    Ok((_, true)) => return post_focused_tvp_diag(desc, ERR_FUNCTION_SEQUENCE),
                    Ok((_, false)) => {}
                    Err(()) => return post_focused_tvp_internal_error(desc),
                }
                let name = {
                    let Ok(mut state) = desc.inner.lock() else {
                        error!("SQLSetDescFieldW: desc mutex poisoned reading focused name");
                        return SQL_ERROR;
                    };
                    free_errors(&mut state);
                    if value_ptr.is_null() {
                        String::new()
                    } else {
                        let Some(name) =
                            read_descriptor_string(&mut state, value_ptr, buffer_length)
                        else {
                            return SQL_ERROR;
                        };
                        name
                    }
                };
                if name.encode_utf16().count() > 129 {
                    return post_focused_tvp_diag(desc, ERR_PARAM_STRING_TRUNCATION);
                }
                if !name.is_empty()
                    && (!name.starts_with('@')
                        || name.len() == 1
                        || !super::escape::is_regular_identifier(&name))
                {
                    return post_focused_tvp_diag(desc, ERR_INVALID_ATTRIBUTE_IDENTIFIER);
                }
                match desc.update_focused_tvp_bindings(
                    record_number,
                    Some(super::set_desc_rec::focused_tvp_initial_binding()),
                    Some(crate::handles::desc::TvpColumnOverrides {
                        ipd_name: Some(std::sync::Arc::new(name)),
                        ..Default::default()
                    }),
                    |_| true,
                    |_| {},
                ) {
                    Ok(Some(true)) => return SQL_SUCCESS,
                    Ok(Some(false)) => {
                        return post_focused_tvp_diag(desc, ERR_INVALID_DESCRIPTOR_INDEX);
                    }
                    Ok(None) => {}
                    Err(()) => return post_focused_tvp_internal_error(desc),
                }
            }
            Ok(None) => {}
            Err(()) => return post_focused_tvp_internal_error(desc),
        }
    }

    let update = |state: &mut DescState| {
        set_desc_field(
            state,
            desc.kind,
            record_number,
            field_identifier,
            value_ptr,
            buffer_length,
        )
    };
    if let Ok(field) = SqlUSmallInt::try_from(field_identifier)
        && ((matches!(desc.kind, DescKind::AppParam | DescKind::Ad) && record_number >= 1)
            || (desc.kind == DescKind::ImpParam
                && record_number >= 1
                && matches!(
                    field,
                    SQL_DESC_LENGTH
                        | SQL_CA_SS_VECTOR_DIMENSION
                        | SQL_DESC_UNNAMED
                        | SQL_DESC_PARAMETER_TYPE
                        | SQL_DESC_OCTET_LENGTH
                        | SQL_DESC_CONCISE_TYPE
                        | SQL_DESC_DATETIME_INTERVAL_CODE
                        | SQL_DESC_PRECISION
                        | SQL_DESC_SCALE
                        | SQL_DESC_TYPE
                )))
        && matches!(
            field,
            SQL_DESC_DATA_PTR
                | SQL_DESC_UNNAMED
                | SQL_DESC_PARAMETER_TYPE
                | SQL_DESC_INDICATOR_PTR
                | SQL_DESC_OCTET_LENGTH_PTR
                | SQL_DESC_OCTET_LENGTH
                | SQL_DESC_LENGTH
                | SQL_CA_SS_VECTOR_DIMENSION
                | SQL_DESC_CONCISE_TYPE
                | SQL_DESC_DATETIME_INTERVAL_CODE
                | SQL_DESC_PRECISION
                | SQL_DESC_SCALE
                | SQL_DESC_TYPE
        )
        && classify_field(desc.kind, field)
            .is_some_and(|access| access.writable && access.scope == FieldScope::Record)
    {
        let may_route = match desc.readers_through(false, true) {
            Ok((_, executing)) => !executing,
            Err(()) => {
                error!("SQLSetDescFieldW: failed checking focused descriptor readers");
                return SQL_ERROR;
            }
        };
        if may_route {
            let odbc_version = (matches!(field, SQL_DESC_CONCISE_TYPE | SQL_DESC_TYPE)
                && desc.kind.is_application()
                && value_ptr as SqlSmallInt == SQL_C_DEFAULT)
                .then(|| super::set_desc_rec::current_odbc_version(desc));
            let focused_type = std::cell::Cell::new(None);
            let validation_diagnostic = std::cell::Cell::new(None);
            let vector_size_over_limit = std::cell::Cell::new(false);
            let ipd_precision = desc.kind == DescKind::ImpParam && field == SQL_DESC_PRECISION;
            let focused_value = match field {
                SQL_DESC_PRECISION | SQL_DESC_SCALE => {
                    let value = SqlSmallInt::try_from(value_ptr as SqlLen).ok();
                    // An IPD precision may be a vector size, checked per binding below.
                    if value.is_none() && !ipd_precision {
                        return post_focused_tvp_diag(desc, ERR_INVALID_ATTRIBUTE_VALUE);
                    }
                    value
                }
                _ => None,
            };
            let is_vector_size = |binding: &crate::params::BoundParam| {
                desc.kind == DescKind::ImpParam
                    && binding.sql_type == SQL_SS_VECTOR
                    && matches!(
                        field,
                        SQL_DESC_LENGTH | SQL_DESC_PRECISION | SQL_DESC_OCTET_LENGTH
                    )
            };
            let focused_length = (field == SQL_DESC_OCTET_LENGTH).then_some(value_ptr as SqlLen);
            let focused_lengths = match (field, desc.kind.is_application()) {
                (SQL_DESC_LENGTH, true) => Some(crate::handles::desc::TvpColumnOverrides {
                    app_length: Some(value_ptr as SqlULen),
                    ..Default::default()
                }),
                (SQL_DESC_OCTET_LENGTH, false) => Some(crate::handles::desc::TvpColumnOverrides {
                    ipd_octet_length: Some(value_ptr as SqlLen),
                    ..Default::default()
                }),
                (SQL_DESC_UNNAMED, false) => Some(crate::handles::desc::TvpColumnOverrides {
                    ipd_name: Some(std::sync::Arc::new(String::new())),
                    ..Default::default()
                }),
                (SQL_CA_SS_VECTOR_DIMENSION, is_application) => {
                    let dimension = u16::try_from(value_ptr as usize).ok();
                    Some(if is_application {
                        crate::handles::desc::TvpColumnOverrides {
                            app_vector_dimension: dimension,
                            ..Default::default()
                        }
                    } else {
                        crate::handles::desc::TvpColumnOverrides {
                            ipd_vector_dimension: dimension,
                            ..Default::default()
                        }
                    })
                }
                _ => None,
            };
            let updated = desc.update_focused_tvp_bindings(
                record_number,
                Some(super::set_desc_rec::focused_tvp_initial_binding()),
                focused_lengths,
                |binding| {
                    if is_vector_size(binding) {
                        match ipd_vector_size_check(value_ptr as SqlULen, binding.decimal_digits) {
                            IpdVectorSize::TooSmall => {
                                validation_diagnostic.set(Some(ERR_VECTOR_BUFFER_SIZE));
                                return false;
                            }
                            IpdVectorSize::OverLimit => vector_size_over_limit.set(true),
                            IpdVectorSize::Valid => {}
                        }
                        return true;
                    }
                    if ipd_precision && focused_value.is_none() {
                        validation_diagnostic.set(Some(ERR_INVALID_ATTRIBUTE_VALUE));
                        return false;
                    }
                    if field == SQL_CA_SS_VECTOR_DIMENSION {
                        if !desc.kind.is_application() && binding.sql_type != SQL_SS_VECTOR {
                            validation_diagnostic.set(Some(ERR_INVALID_DESCRIPTOR_FIELD));
                            return false;
                        }
                        if u16::try_from(value_ptr as usize).is_err() {
                            validation_diagnostic.set(Some(ERR_INVALID_ATTRIBUTE_VALUE));
                            return false;
                        }
                    }
                    if field == SQL_DESC_UNNAMED && value_ptr as SqlLen != SQL_UNNAMED {
                        validation_diagnostic.set(Some(ERR_INVALID_DESCRIPTOR_FIELD));
                        return false;
                    }
                    if field == SQL_DESC_PARAMETER_TYPE
                        && !matches!(
                            SqlSmallInt::try_from(value_ptr as SqlLen),
                            Ok(SQL_PARAM_INPUT | SQL_PARAM_INPUT_OUTPUT | SQL_PARAM_OUTPUT)
                        )
                    {
                        validation_diagnostic.set(Some(ERR_INVALID_PARAMETER_TYPE));
                        return false;
                    }
                    if desc.kind == DescKind::ImpParam
                        && matches!(
                            field,
                            SQL_DESC_CONCISE_TYPE
                                | SQL_DESC_DATETIME_INTERVAL_CODE
                                | SQL_DESC_PRECISION
                                | SQL_DESC_SCALE
                                | SQL_DESC_TYPE
                        )
                    {
                        match focused_tvp_type_after_set(
                            binding,
                            desc.kind,
                            field,
                            value_ptr,
                            odbc_version,
                        ) {
                            Some(value) => {
                                focused_type.set(Some(value));
                                return true;
                            }
                            None => {
                                validation_diagnostic.set(Some(match field {
                                    SQL_DESC_TYPE | SQL_DESC_CONCISE_TYPE => {
                                        ERR_INVALID_SQL_DATA_TYPE
                                    }
                                    _ => ERR_INVALID_PRECISION_OR_SCALE,
                                }));
                                return false;
                            }
                        }
                    }
                    match (field, focused_value) {
                        (SQL_DESC_SCALE, Some(_)) if desc.kind == DescKind::ImpParam => {
                            match focused_tvp_type_after_set(
                                binding,
                                desc.kind,
                                field,
                                value_ptr,
                                odbc_version,
                            ) {
                                Some(value) => {
                                    focused_type.set(Some(value));
                                    true
                                }
                                None => {
                                    validation_diagnostic.set(Some(ERR_INVALID_PRECISION_OR_SCALE));
                                    false
                                }
                            }
                        }
                        (
                            SQL_DESC_CONCISE_TYPE | SQL_DESC_TYPE | SQL_DESC_DATETIME_INTERVAL_CODE,
                            _,
                        ) => {
                            match focused_tvp_type_after_set(
                                binding,
                                desc.kind,
                                field,
                                value_ptr,
                                odbc_version,
                            ) {
                                Some(value) => {
                                    focused_type.set(Some(value));
                                    true
                                }
                                None => {
                                    validation_diagnostic.set(Some(ERR_INVALID_C_DATA_TYPE));
                                    false
                                }
                            }
                        }
                        (SQL_DESC_PRECISION, Some(precision)) => {
                            binding.c_type != SQL_C_NUMERIC
                                || ((1..=SQL_PREC_NUMERIC).contains(&precision)
                                    && binding.app_scale <= precision)
                        }
                        (SQL_DESC_SCALE, Some(scale)) => {
                            !matches!(binding.c_type, SQL_C_NUMERIC | SQL_DECIMAL)
                                || scale <= binding.app_precision
                        }
                        _ => true,
                    }
                },
                |binding| {
                    if is_vector_size(binding) {
                        binding.column_size = value_ptr as SqlULen;
                        return;
                    }
                    if desc.kind == DescKind::ImpParam {
                        match field {
                            SQL_DESC_PARAMETER_TYPE => {
                                if let Ok(direction) = SqlSmallInt::try_from(value_ptr as SqlLen) {
                                    binding.input_output_type = direction;
                                }
                            }
                            SQL_DESC_LENGTH => {
                                binding.column_size = value_ptr as SqlULen;
                            }
                            SQL_DESC_CONCISE_TYPE | SQL_DESC_TYPE => {
                                if let Some((sql_type, precision, scale, code)) = focused_type.get()
                                {
                                    binding.sql_type = sql_type;
                                    binding.sql_datetime_interval_code = Some(code);
                                    if parameter_size_is_precision(sql_type) {
                                        binding.column_size =
                                            SqlULen::try_from(precision).unwrap_or_default();
                                    }
                                    binding.decimal_digits = scale;
                                }
                            }
                            SQL_DESC_PRECISION => {
                                if let Some((_, precision, _, _)) = focused_type.get() {
                                    if datetime_interval_code_for(binding.sql_type) != 0 {
                                        binding.decimal_digits = precision;
                                    } else {
                                        binding.column_size =
                                            SqlULen::try_from(precision).unwrap_or_default();
                                    }
                                }
                            }
                            SQL_DESC_SCALE => {
                                if let Some((_, _, scale, _)) = focused_type.get() {
                                    binding.decimal_digits = scale;
                                }
                            }
                            SQL_DESC_DATETIME_INTERVAL_CODE => {
                                if let Some((_, _, _, code)) = focused_type.get() {
                                    binding.sql_datetime_interval_code = Some(code);
                                }
                            }
                            _ => {}
                        }
                        return;
                    }
                    match field {
                        SQL_DESC_LENGTH => {}
                        SQL_DESC_DATA_PTR => binding.parameter_value_ptr = value_ptr,
                        SQL_DESC_INDICATOR_PTR => {
                            binding.strlen_or_ind_ptr = value_ptr.cast::<SqlLen>()
                        }
                        SQL_DESC_OCTET_LENGTH_PTR => {
                            binding.octet_length_ptr = value_ptr.cast::<SqlLen>()
                        }
                        SQL_DESC_OCTET_LENGTH => {
                            if let Some(length) = focused_length {
                                binding.buffer_length = length;
                            }
                        }
                        SQL_DESC_PRECISION => {
                            if let Some(precision) = focused_value {
                                binding.app_precision = precision;
                            }
                        }
                        SQL_DESC_SCALE => {
                            if desc.kind == DescKind::ImpParam {
                                if let Some((_, _, scale, _)) = focused_type.get() {
                                    binding.decimal_digits = scale;
                                }
                            } else if let Some(scale) = focused_value {
                                binding.app_scale = scale;
                            }
                        }
                        SQL_DESC_DATETIME_INTERVAL_CODE => {
                            if let Some((_, _, _, code)) = focused_type.get() {
                                binding.app_datetime_interval_code = Some(code);
                            }
                        }
                        SQL_DESC_CONCISE_TYPE | SQL_DESC_TYPE => {
                            if let Some((c_type, precision, scale, code)) = focused_type.get() {
                                binding.c_type = c_type;
                                binding.app_datetime_interval_code = Some(code);
                                binding.app_precision = precision;
                                binding.app_scale = scale;
                                binding.parameter_value_ptr = std::ptr::null_mut();
                            }
                        }
                        // The value lives in the column override; like msodbcsql's
                        // AD setter (`sqlcdesc.cpp:4252`), the write unbinds.
                        SQL_CA_SS_VECTOR_DIMENSION => {
                            binding.parameter_value_ptr = std::ptr::null_mut();
                        }
                        other => {
                            error!(
                                field = other,
                                "SQLSetDescFieldW: focused application field has no update"
                            );
                        }
                    }
                },
            );
            match updated {
                Ok(Some(true)) if vector_size_over_limit.get() => {
                    return post_focused_tvp_diag(desc, ERR_VECTOR_BUFFER_SIZE);
                }
                Ok(Some(true)) => {
                    let Ok(mut state) = desc.inner.lock() else {
                        error!("SQLSetDescFieldW: desc mutex poisoned clearing diagnostics");
                        return SQL_ERROR;
                    };
                    free_errors(&mut state);
                    return SQL_SUCCESS;
                }
                Ok(Some(false)) => {
                    error!(
                        field,
                        "SQLSetDescFieldW: invalid focused descriptor field value"
                    );
                    return post_focused_tvp_diag(
                        desc,
                        validation_diagnostic
                            .get()
                            .unwrap_or(ERR_INVALID_PRECISION_OR_SCALE),
                    );
                }
                Ok(None) => {}
                Err(()) => {
                    if let Ok(mut state) = desc.inner.lock() {
                        post_sql_error(
                            &mut state,
                            crate::api::sqlstate::SQLSTATE_HY000,
                            0,
                            "Internal error updating focused table-valued parameter descriptor",
                        );
                    }
                    return SQL_ERROR;
                }
            }
        }
    }
    // The IRD/IPD status and rows-processed pointers alias attributes that
    // `SQLSetStmtAttrW` refuses mid-fetch/execute; refuse this spelling too.
    let header_pointer = matches!(
        SqlUSmallInt::try_from(field_identifier),
        Ok(SQL_DESC_ARRAY_STATUS_PTR | SQL_DESC_ROWS_PROCESSED_PTR)
    );
    match desc.kind {
        DescKind::ImpRow if header_pointer => {
            desc.update_definition_gated(record_number, "SQLSetDescFieldW", true, false, update)
        }
        DescKind::ImpParam if header_pointer => {
            desc.update_definition_gated(record_number, "SQLSetDescFieldW", false, true, update)
        }
        _ => desc.update_definition(record_number, "SQLSetDescFieldW", update),
    }
}

fn set_focused_tvp_header_field(
    desc: &DescHandle,
    record_number: SqlSmallInt,
    field_identifier: SqlSmallInt,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> Option<SqlReturn> {
    let field = SqlUSmallInt::try_from(field_identifier).ok()?;
    let is_count = field == SQL_DESC_COUNT;
    if if is_count {
        !matches!(
            desc.kind,
            DescKind::AppParam | DescKind::Ad | DescKind::ImpParam
        )
    } else {
        !matches!(desc.kind, DescKind::AppParam | DescKind::Ad)
    } {
        return None;
    }
    if !matches!(
        field,
        SQL_DESC_COUNT | SQL_DESC_ARRAY_SIZE | SQL_DESC_BIND_OFFSET_PTR | SQL_DESC_BIND_TYPE
    ) || !classify_field(desc.kind, field)
        .is_some_and(|access| access.writable && access.scope == FieldScope::Header)
    {
        return None;
    }
    let may_route = match desc.readers_through(false, true) {
        Ok((_, executing)) => !executing,
        Err(()) => {
            error!("SQLSetDescFieldW: failed checking focused descriptor headers");
            return Some(SQL_ERROR);
        }
    };
    if !may_route {
        return Some(post_focused_tvp_diag(desc, ERR_FUNCTION_SEQUENCE));
    }
    if is_count {
        let mut scratch = DescState {
            diag_records: Default::default(),
            header: Default::default(),
            records: Vec::new(),
            data_classification: None,
        };
        let result = set_desc_field(
            &mut scratch,
            desc.kind,
            0,
            field_identifier,
            value_ptr,
            buffer_length,
        );
        if result == SQL_ERROR {
            let Ok(mut state) = desc.inner.lock() else {
                error!("SQLSetDescFieldW: desc mutex poisoned copying child-count diagnostics");
                return Some(SQL_ERROR);
            };
            free_errors(&mut state);
            state.diag_records = scratch.diag_records;
            return Some(SQL_ERROR);
        }
        return match desc.update_focused_tvp_record_count(scratch.records.len()) {
            Ok(Some(true)) => {
                let Ok(mut state) = desc.inner.lock() else {
                    error!(
                        "SQLSetDescFieldW: desc mutex poisoned clearing child-count diagnostics"
                    );
                    return Some(SQL_ERROR);
                };
                free_errors(&mut state);
                state.diag_records = scratch.diag_records;
                Some(result)
            }
            Ok(None) => None,
            Ok(Some(false)) | Err(()) => Some(post_focused_tvp_internal_error(desc)),
        };
    }
    let header = match desc.focused_tvp_layout_header() {
        Ok(Some(header)) => header,
        Ok(None) => return None,
        Err(()) => return Some(post_focused_tvp_internal_error(desc)),
    };
    let mut scratch = DescState {
        diag_records: Default::default(),
        header,
        records: Vec::new(),
        data_classification: None,
    };
    let result = set_desc_field(
        &mut scratch,
        desc.kind,
        record_number,
        field_identifier,
        value_ptr,
        buffer_length,
    );
    if result == SQL_ERROR {
        let Ok(mut state) = desc.inner.lock() else {
            error!("SQLSetDescFieldW: desc mutex poisoned copying child-header diagnostics");
            return Some(SQL_ERROR);
        };
        free_errors(&mut state);
        state.diag_records = scratch.diag_records;
        return Some(SQL_ERROR);
    }
    let updated = desc.update_focused_tvp_layout_headers(|target| match field {
        SQL_DESC_ARRAY_SIZE => target.array_size = scratch.header.array_size,
        SQL_DESC_BIND_OFFSET_PTR => target.bind_offset_ptr = scratch.header.bind_offset_ptr,
        SQL_DESC_BIND_TYPE => target.bind_type = scratch.header.bind_type,
        _ => unreachable!(),
    });
    match updated {
        Ok(Some(true)) => {
            let Ok(mut state) = desc.inner.lock() else {
                error!("SQLSetDescFieldW: desc mutex poisoned clearing child-header diagnostics");
                return Some(SQL_ERROR);
            };
            free_errors(&mut state);
            state.diag_records = scratch.diag_records;
            Some(result)
        }
        Ok(None | Some(false)) => Some(post_focused_tvp_internal_error(desc)),
        Err(()) => Some(post_focused_tvp_internal_error(desc)),
    }
}

fn post_focused_tvp_internal_error(desc: &DescHandle) -> SqlReturn {
    let Ok(mut state) = desc.inner.lock() else {
        error!("SQLSetDescFieldW: desc mutex poisoned posting focused-header error");
        return SQL_ERROR;
    };
    free_errors(&mut state);
    post_sql_error(
        &mut state,
        crate::api::sqlstate::SQLSTATE_HY000,
        0,
        "Internal error updating focused table-valued parameter descriptor header",
    );
    SQL_ERROR
}

fn focused_tvp_type_after_set(
    binding: &crate::params::BoundParam,
    kind: DescKind,
    field: SqlUSmallInt,
    value_ptr: SqlPointer,
    odbc_version: Option<OdbcVersion>,
) -> Option<(SqlSmallInt, SqlSmallInt, SqlSmallInt, SqlSmallInt)> {
    let mut apd_record = DescRecord::default_for(DescKind::AppParam);
    let mut ipd_record = DescRecord::default_for(DescKind::ImpParam);
    binding.write_to_records(&mut apd_record, &mut ipd_record);
    let record = if kind == DescKind::ImpParam {
        ipd_record
    } else {
        apd_record.precision = binding.app_precision;
        apd_record.scale = binding.app_scale;
        apd_record
    };
    let mut state = DescState {
        diag_records: Default::default(),
        header: Default::default(),
        records: vec![record],
        data_classification: None,
    };
    if set_desc_field(
        &mut state,
        kind,
        1,
        SqlSmallInt::try_from(field).ok()?,
        value_ptr,
        0,
    ) != SQL_SUCCESS
    {
        return None;
    }
    let record = state.record(1)?;
    let concise_type = if kind.is_application() && record.concise_type == SQL_C_DEFAULT {
        resolve_default_c_type(binding.sql_type, odbc_version?)?
    } else {
        record.concise_type
    };
    let datetime_interval_code = if field == SQL_DESC_DATETIME_INTERVAL_CODE {
        record.datetime_interval_code
    } else if kind.is_application() && record.concise_type == SQL_C_DEFAULT {
        datetime_interval_code_for(concise_type)
    } else {
        record.datetime_interval_code
    };
    Some((
        concise_type,
        record.precision,
        record.scale,
        datetime_interval_code,
    ))
}

fn post_focused_tvp_diag(
    desc: &DescHandle,
    diagnostic: crate::api::sqlstate::DiagMsg,
) -> SqlReturn {
    let Ok(mut state) = desc.inner.lock() else {
        error!("SQLSetDescFieldW: desc mutex poisoned posting focused TVP diagnostic");
        return SQL_ERROR;
    };
    free_errors(&mut state);
    post_diag(&mut state, diagnostic);
    SQL_ERROR
}

fn set_desc_field(
    state: &mut DescState,
    kind: DescKind,
    record_number: SqlSmallInt,
    field_identifier: SqlSmallInt,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> SqlReturn {
    let Ok(field) = SqlUSmallInt::try_from(field_identifier) else {
        error!(
            field_identifier,
            "SQLSetDescFieldW: negative field identifier"
        );
        post_diag(state, ERR_INVALID_DESCRIPTOR_FIELD);
        return SQL_ERROR;
    };

    // Blanket IRD gate, checked before general field validity — mirrors
    // msodbcsql's literal order (`sqlcdesc.cpp:1399-1405`): every IRD field
    // write is rejected except these two header pointer fields.
    if kind == DescKind::ImpRow
        && field != SQL_DESC_ROWS_PROCESSED_PTR
        && field != SQL_DESC_ARRAY_STATUS_PTR
    {
        error!("SQLSetDescFieldW: cannot modify an implementation row descriptor");
        post_diag(state, ERR_CANNOT_MODIFY_IRD);
        return SQL_ERROR;
    }

    let Some(access) = classify_field(kind, field) else {
        error!(
            field,
            ?kind,
            "SQLSetDescFieldW: field not valid for this descriptor kind"
        );
        post_diag(state, ERR_INVALID_DESCRIPTOR_FIELD);
        return SQL_ERROR;
    };

    if !access.writable {
        error!(field, "SQLSetDescFieldW: field is not writable");
        post_diag(state, ERR_INVALID_DESCRIPTOR_FIELD);
        return SQL_ERROR;
    }

    match access.scope {
        FieldScope::Header if field == SQL_DESC_COUNT => {
            set_record_count_field(state, kind, value_ptr)
        }
        FieldScope::Header => set_header_field(state, field, value_ptr),
        FieldScope::Record => {
            if record_number < 1 {
                error!(record_number, "SQLSetDescFieldW: invalid record number");
                post_diag(state, ERR_INVALID_DESCRIPTOR_INDEX);
                return SQL_ERROR;
            }
            let Ok(count) = usize::try_from(record_number) else {
                post_diag(state, ERR_INVALID_DESCRIPTOR_INDEX);
                return SQL_ERROR;
            };
            // Growing on demand: msodbcsql calls AllocPlex before the
            // field-specific setter for any record write, which can grow
            // SQL_DESC_COUNT even if that setter later fails
            // (sqlcdesc.cpp:1587-1614). Mirrored here rather than validating
            // first, so behavior matches on the failure path too.
            if count > state.records.len() {
                state.set_record_count(count, kind);
            }
            set_record_field(state, kind, record_number, field, value_ptr, buffer_length)
        }
    }
}

/// `SQL_DESC_COUNT` write: grows or shrinks the record plex.
fn set_record_count_field(
    state: &mut DescState,
    kind: DescKind,
    value_ptr: SqlPointer,
) -> SqlReturn {
    let requested = value_ptr as SqlULen;
    let Ok(max) = usize::try_from(SqlSmallInt::MAX) else {
        return SQL_ERROR; // unreachable: SqlSmallInt::MAX always fits usize
    };
    if requested > max {
        error!(requested, "SQLSetDescFieldW: SQL_DESC_COUNT out of range");
        post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
        return SQL_ERROR;
    }
    state.set_record_count(requested, kind);
    SQL_SUCCESS
}

/// Clamps a requested rowset/array size to `i32::MAX`, returning the value to
/// store and whether the request had to be reduced.
///
/// msodbcsql applies this same bound with the same `01S02` from two
/// independent places: this file's `SQL_DESC_ARRAY_SIZE` branch, and
/// `IsSetStmtOptionValid`'s shared `case SQL_ROWSET_SIZE:` /
/// `case SQL_ATTR_ROW_ARRAY_SIZE:` branch (`odbc/sqlcmisc.cpp`). It is
/// deliberately *not* applied to `SQL_ATTR_PARAMSET_SIZE`, which that same
/// validator lists under `// Attributes with no validation` — see
/// `set_stmt_attr::ArraySizeClamp`, which carries that table.
///
/// `i32::MAX` always fits `SqlULen` (`usize`), so the cast cannot truncate.
pub(crate) fn clamp_array_size(requested: SqlULen) -> (SqlULen, bool) {
    let max = i32::MAX as SqlULen;
    if requested > max {
        (max, true)
    } else {
        (requested, false)
    }
}

/// Header fields other than `SQL_DESC_COUNT` (handled by the caller since it
/// needs the record list, not just the header).
fn set_header_field(
    state: &mut DescState,
    field: SqlUSmallInt,
    value_ptr: SqlPointer,
) -> SqlReturn {
    match field {
        SQL_DESC_ARRAY_SIZE => {
            let requested = value_ptr as SqlULen;
            // Zero is not a valid rowset size — matches this crate's own
            // SQL_ATTR_ROW_ARRAY_SIZE / SQL_ATTR_PARAMSET_SIZE validation
            // (set_stmt_attr.rs) and the ODBC-mandated minimum of 1 row per
            // rowset. Deliberate divergence from msodbcsql, which stores 0
            // unvalidated and only clamps the upper bound: registry entry 25
            // in docs/parity-deviations.md owns that decision — do not "fix"
            // this back toward msodbcsql's behavior without updating it.
            if requested == 0 {
                error!("SQLSetDescFieldW: SQL_DESC_ARRAY_SIZE of 0 is invalid");
                post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
                return SQL_ERROR;
            }
            let (stored, clamped) = clamp_array_size(requested);
            state.header.array_size = stored;
            if clamped {
                // Clamped with 01S02, matching msodbcsql (sqlcdesc.cpp:4161-4167).
                post_diag(state, WARN_ARRAY_SIZE_CHANGED);
                return SQL_SUCCESS_WITH_INFO;
            }
            SQL_SUCCESS
        }
        SQL_DESC_ARRAY_STATUS_PTR => {
            state.header.array_status_ptr = value_ptr;
            SQL_SUCCESS
        }
        SQL_DESC_BIND_OFFSET_PTR => {
            state.header.bind_offset_ptr = value_ptr;
            SQL_SUCCESS
        }
        SQL_DESC_BIND_TYPE => {
            // Stored unvalidated at full width, like msodbcsql's
            // `SetADHeaderField` (measured: 0x80000000 succeeds there).
            state.header.bind_type = value_ptr as SqlULen;
            SQL_SUCCESS
        }
        SQL_DESC_ROWS_PROCESSED_PTR => {
            state.header.rows_processed_ptr = value_ptr;
            SQL_SUCCESS
        }
        _ => {
            debug_assert!(
                false,
                "classify_field allowed an unmapped writable header field"
            );
            post_diag(state, ERR_INVALID_DESCRIPTOR_FIELD);
            SQL_ERROR
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IpdVectorSize {
    TooSmall,
    OverLimit,
    Valid,
}

/// msodbcsql's IPD vector size check (`sqlcdesc.cpp:1783-1860`), shared by
/// `SQL_DESC_LENGTH`, `SQL_DESC_PRECISION` and `SQL_DESC_OCTET_LENGTH`. A size
/// below the struct is refused unchanged. A size whose wire form reaches
/// `SQL_PREC_VECTOR` (8000, so this also refuses the largest real vector) is
/// stored and then reported, which is what msodbcsql 18.7 does.
pub(crate) fn ipd_vector_size_check(size: SqlULen, base_type: SqlSmallInt) -> IpdVectorSize {
    const SQL_PREC_VECTOR: SqlULen = 8000;
    const VECTOR_HEADER_SIZE: SqlULen = 8;
    let header = size_of::<crate::api::odbc_types::SqlSsVectorLayout>() as SqlULen;
    if size < header {
        return IpdVectorSize::TooSmall;
    }
    let wire_element = if base_type == 1 { 2 } else { 4 };
    let wire_size = (size - header) / 4 * wire_element + VECTOR_HEADER_SIZE;
    if wire_size >= SQL_PREC_VECTOR {
        IpdVectorSize::OverLimit
    } else {
        IpdVectorSize::Valid
    }
}

/// Record fields. The record at `record_number` already exists — the caller
/// grows the plex before dispatching here.
fn set_record_field(
    state: &mut DescState,
    kind: DescKind,
    record_number: SqlSmallInt,
    field: SqlUSmallInt,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> SqlReturn {
    match field {
        crate::api::odbc_types::SQL_CA_SS_VECTOR_DIMENSION => {
            // msodbcsql checks the SQL type only on the IPD; an application
            // record stores the value and, like other binding fields, unbinds.
            if !kind.is_application()
                && !state.record(record_number).is_some_and(|record| {
                    record.concise_type == crate::api::odbc_types::SQL_SS_VECTOR
                })
            {
                post_diag(state, ERR_INVALID_DESCRIPTOR_FIELD);
                return SQL_ERROR;
            }
            let Ok(dimensions) = u16::try_from(value_ptr as usize) else {
                post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
                return SQL_ERROR;
            };
            let unbind = kind.is_application();
            write_record_field(state, record_number, |record| {
                record.vector_dimension = dimensions;
                if unbind {
                    record.data_ptr = std::ptr::null_mut();
                    record.data_bound = false;
                }
            })
        }
        SQL_DESC_CONCISE_TYPE | SQL_DESC_TYPE => {
            set_type(state, kind, record_number, field, value_ptr)
        }
        SQL_DESC_LENGTH | SQL_DESC_PRECISION | SQL_DESC_OCTET_LENGTH
            if kind == DescKind::ImpParam
                && state.record(record_number).is_some_and(|record| {
                    record.concise_type == crate::api::odbc_types::SQL_SS_VECTOR
                }) =>
        {
            let size = value_ptr as SqlULen;
            let base_type = state.record(record_number).map_or(0, |record| record.scale);
            let check = ipd_vector_size_check(size, base_type);
            if check == IpdVectorSize::TooSmall {
                post_diag(state, ERR_VECTOR_BUFFER_SIZE);
                return SQL_ERROR;
            }
            let rc = write_record_field(state, record_number, |record| {
                record.set_ipd_vector_size(size);
                record.explicitly_bound = true;
            });
            if rc == SQL_SUCCESS && check == IpdVectorSize::OverLimit {
                post_diag(state, ERR_VECTOR_BUFFER_SIZE);
                return SQL_ERROR;
            }
            rc
        }
        SQL_DESC_DATETIME_INTERVAL_CODE => {
            let Ok(code) = SqlSmallInt::try_from(value_ptr as SqlLen) else {
                post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
                return SQL_ERROR;
            };
            write_record_field(state, record_number, |r| {
                r.datetime_interval_code = code;
                r.explicitly_bound = true;
            })
        }
        SQL_DESC_LENGTH => {
            let len = value_ptr as SqlULen;
            write_record_field(state, record_number, |r| {
                r.length = len;
                r.explicitly_bound = true;
            })
        }
        SQL_DESC_OCTET_LENGTH => {
            let len = value_ptr as SqlLen;
            write_record_field(state, record_number, |r| {
                r.octet_length = len;
                r.explicitly_bound = true;
            })
        }
        SQL_DESC_PRECISION => set_precision(state, record_number, value_ptr),
        SQL_DESC_SCALE => set_scale(state, kind, record_number, value_ptr),
        SQL_DESC_NAME => set_name(state, record_number, value_ptr, buffer_length),
        SQL_CA_SS_UDT_CATALOG_NAME
        | SQL_CA_SS_UDT_SCHEMA_NAME
        | SQL_CA_SS_UDT_TYPE_NAME
        | SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME
        | SQL_CA_SS_CATALOG_NAME
        | SQL_CA_SS_SCHEMA_NAME
        | SQL_CA_SS_TYPE_NAME => {
            set_user_type_name(state, field, record_number, value_ptr, buffer_length)
        }
        SQL_DESC_UNNAMED => set_unnamed(state, record_number, value_ptr),
        SQL_DESC_PARAMETER_TYPE => set_parameter_type(state, record_number, value_ptr),
        SQL_DESC_DATA_PTR => set_data_ptr(state, record_number, value_ptr),
        SQL_DESC_INDICATOR_PTR => {
            write_record_field(state, record_number, |r| r.indicator_ptr = value_ptr)
        }
        SQL_DESC_OCTET_LENGTH_PTR => {
            write_record_field(state, record_number, |r| r.octet_length_ptr = value_ptr)
        }
        _ => {
            debug_assert!(
                false,
                "classify_field allowed an unmapped writable record field"
            );
            post_diag(state, ERR_INVALID_DESCRIPTOR_FIELD);
            SQL_ERROR
        }
    }
}

/// Writes a validated value into an existing record via a closure, so
/// validation (which needs `&mut DescState` to post diagnostics) and the
/// mutation (which needs `&mut DescRecord`) never borrow `state` at once.
pub(super) fn write_record_field(
    state: &mut DescState,
    record_number: SqlSmallInt,
    f: impl FnOnce(&mut DescRecord),
) -> SqlReturn {
    let Some(record) = state.record_mut(record_number) else {
        debug_assert!(false, "record should already exist — grown before dispatch");
        return SQL_ERROR;
    };
    f(record);
    SQL_SUCCESS
}

/// `SQL_DESC_TYPE` / `SQL_DESC_CONCISE_TYPE` write. Also derives
/// `SQL_DESC_DATETIME_INTERVAL_CODE` from the resolved concise type so the
/// two fields cannot go stale relative to each other
/// (`datetime_interval_code_for`).
///
/// AD (ARD/APD) concise types are C types, validated exactly like
/// `SQLBindParameter` validates `ValueType` (`canonical_c_type` +
/// `is_valid_c_type`). The verbose `SQL_DESC_TYPE = SQL_DATETIME` form still
/// resolves from `SQL_DESC_DATETIME_INTERVAL_CODE`; `SQL_DESC_CONCISE_TYPE`
/// accepts the corresponding concise C type.
///
/// IPD types are SQL types. `SQL_DESC_TYPE = SQL_DATETIME` (the verbose
/// family marker, `9`) is the standard way to bind a DATE/TIME/TIMESTAMP
/// subtype through a descriptor: `SQL_DESC_DATETIME_INTERVAL_CODE` picks the
/// member, in either write order, and the concise type is derived from
/// whichever is currently stored (matches msodbcsql's own fallthrough,
/// `sqlcdesc.cpp:1635-1641`). This is legal precisely *because*
/// `SQL_DESC_DATETIME_INTERVAL_CODE` is a distinct field that disambiguates
/// it — unlike `SQLBindParameter`'s `ParameterType` (a single scalar
/// argument with no paired subtype field), where `9` is genuinely ambiguous
/// between the 2.x concise `SQL_DATE` spelling and the 3.x verbose
/// `SQL_DATETIME` marker (`.github/instructions/mssql-odbc.instructions.md`).
/// Every other IPD type — including a concise value written through
/// `SQL_DESC_CONCISE_TYPE`, or through `SQL_DESC_TYPE` itself — is validated
/// the same way `SQLBindParameter` validates `ParameterType`
/// (`classify_parameter_sql_type`).
pub(super) fn set_type(
    state: &mut DescState,
    kind: DescKind,
    record_number: SqlSmallInt,
    field: SqlUSmallInt,
    value_ptr: SqlPointer,
) -> SqlReturn {
    let Ok(requested) = SqlSmallInt::try_from(value_ptr as SqlLen) else {
        post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
        return SQL_ERROR;
    };

    let resolved = if field == SQL_DESC_TYPE && requested == SQL_DATETIME {
        let current_code = state
            .record(record_number)
            .map(|r| r.datetime_interval_code)
            .unwrap_or(0);
        let Some(concise) = concise_type_for_datetime_code(current_code) else {
            error!(
                "SQLSetDescFieldW: SQL_DESC_TYPE=SQL_DATETIME set before a valid \
                 SQL_DESC_DATETIME_INTERVAL_CODE"
            );
            post_diag(state, ERR_INCONSISTENT_DESCRIPTOR_INFO);
            return SQL_ERROR;
        };
        concise
    } else if kind.is_application() {
        let canonical = canonical_c_type(requested);
        if !is_valid_c_type(canonical) {
            error!(requested, "SQLSetDescFieldW: invalid application C type");
            post_diag(state, ERR_INVALID_C_DATA_TYPE);
            return SQL_ERROR;
        }
        canonical
    } else {
        match classify_parameter_sql_type(requested) {
            SqlTypeSupport::Supported => requested,
            SqlTypeSupport::NotImplemented => {
                error!(requested, "SQLSetDescFieldW: SQL type not implemented");
                post_diag(state, ERR_OPTIONAL_FEATURE_NOT_IMPLEMENTED);
                return SQL_ERROR;
            }
            SqlTypeSupport::Invalid => {
                error!(requested, "SQLSetDescFieldW: invalid SQL data type");
                post_diag(state, ERR_INVALID_SQL_DATA_TYPE);
                return SQL_ERROR;
            }
        }
    };

    // Scoped to every application-descriptor kind (AppRow/AppParam/Ad), not
    // just AppParam: msodbcsql's SQL_DESC_TYPE/CONCISE_TYPE handler resets
    // `rgbValue` to `NOT_BOUND` and calls `SetTypeDefaults` whenever
    // `ObjectType == SQL_HANDLE_AD` (`sqlcdesc.cpp:1736-1740`), and that one
    // object type covers the implicit ARD, the implicit APD, and any
    // explicit descriptor alike (`sqlsrv.h:542`, `DescKind::is_application`
    // doc comment) -- retail never special-cases APD over ARD here. An
    // already-bound fetch column genuinely gets unbound when its C type is
    // retyped through the ARD, matching retail; see
    // `changing_ard_type_to_numeric_resets_defaults_and_unbinds_data` below.
    let is_application_desc = kind.is_application();
    write_record_field(state, record_number, |r| {
        r.concise_type = resolved;
        r.datetime_interval_code = datetime_interval_code_for(resolved);
        if is_application_desc {
            r.data_ptr = std::ptr::null_mut();
            r.data_bound = false;
            r.apply_app_type_defaults(resolved);
        }
        r.explicitly_bound = true;
    })
}

/// Inverse of [`datetime_interval_code_for`]: the concise date/time type a
/// verbose `SQL_DESC_TYPE = SQL_DATETIME` write resolves to, given the
/// record's currently-stored `SQL_DESC_DATETIME_INTERVAL_CODE`. `None` if no
/// recognized code is stored yet.
fn concise_type_for_datetime_code(code: SqlSmallInt) -> Option<SqlSmallInt> {
    let date = SqlSmallInt::try_from(SQL_CODE_DATE).ok()?;
    let time = SqlSmallInt::try_from(SQL_CODE_TIME).ok()?;
    let timestamp = SqlSmallInt::try_from(SQL_CODE_TIMESTAMP).ok()?;
    if code == date {
        Some(SQL_TYPE_DATE)
    } else if code == time {
        Some(SQL_TYPE_TIME)
    } else if code == timestamp {
        Some(SQL_TYPE_TIMESTAMP)
    } else {
        None
    }
}

/// The `SQL_DESC_DATETIME_INTERVAL_CODE` a concise type couples to: the
/// three ODBC 3.x date/time concise types carry their matching code, every
/// other type carries none. The ODBC interval family
/// (`SQL_INTERVAL_YEAR..SQL_INTERVAL_MINUTE_TO_SECOND`) is not modeled here:
/// SQL Server has no interval SQL type, so no concise interval value can
/// reach a descriptor record through this driver's execution path.
pub(crate) fn datetime_interval_code_for(concise_type: SqlSmallInt) -> SqlSmallInt {
    let code = match concise_type {
        SQL_TYPE_DATE => SQL_CODE_DATE,
        SQL_TYPE_TIME => SQL_CODE_TIME,
        SQL_TYPE_TIMESTAMP => SQL_CODE_TIMESTAMP,
        _ => return 0,
    };
    SqlSmallInt::try_from(code).unwrap_or(0)
}

/// `SQL_DESC_PRECISION` write. When the record's concise type is
/// `SQL_C_NUMERIC`, enforces msodbcsql's `CheckADDescRecConsistency` bound
/// (`1..=SQL_PREC_NUMERIC`, `sqlcdesc.cpp:11384-11389`) immediately rather
/// than deferring to an execute-time consistency pass this driver does not
/// have yet — task AB#47297 calls out "numeric value representation"
/// validation as this PR's job.
pub(super) fn set_precision(
    state: &mut DescState,
    record_number: SqlSmallInt,
    value_ptr: SqlPointer,
) -> SqlReturn {
    let Ok(precision) = SqlSmallInt::try_from(value_ptr as SqlLen) else {
        post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
        return SQL_ERROR;
    };

    let is_numeric = state.record(record_number).map(|r| r.concise_type) == Some(SQL_C_NUMERIC);
    if is_numeric && !(1..=SQL_PREC_NUMERIC).contains(&precision) {
        error!(
            precision,
            "SQLSetDescFieldW: invalid SQL_C_NUMERIC precision"
        );
        post_diag(state, ERR_INVALID_PRECISION_OR_SCALE);
        return SQL_ERROR;
    }

    write_record_field(state, record_number, |r| {
        r.precision = precision;
        r.explicitly_bound = true;
    })
}

/// `SQL_DESC_SCALE` write. Same `SQL_C_NUMERIC` consistency bound as
/// [`set_precision`]: scale must be `<= precision`
/// (`sqlcdesc.cpp:11391-11394`). Negative scales are valid only on an
/// application descriptor (ARD/APD/AD): msodbcsql's `CheckADDescRecConsistency`
/// bounds only the upper end for `SQL_C_NUMERIC` (`sqlcdesc.cpp:11391-11394`).
/// `SQL_C_NUMERIC` and `SQL_NUMERIC` share the same numeric value (`2`), so an
/// IPD record's SQL type can equal this same constant; there msodbcsql's
/// separate `CheckSqlPrecScale<FALSE>` (`sqlcdesc.cpp:11511-11536`) compares
/// the scale as unsigned, which rejects any negative value outright for a 3.x
/// app. Reusing the AD-only allowance for an IPD record would let a bound
/// `SQL_NUMERIC` parameter accept a negative `SQL_DESC_SCALE` that msodbcsql
/// (and the RPC wire format) would never allow. `CheckSqlPrecScale<FALSE>`
/// (`sqlcdesc.cpp:11527-11539`) applies the identical bound to `SQL_DECIMAL`,
/// so an IPD record's SQL type check also matches that constant.
pub(super) fn set_scale(
    state: &mut DescState,
    kind: DescKind,
    record_number: SqlSmallInt,
    value_ptr: SqlPointer,
) -> SqlReturn {
    let Ok(scale) = SqlSmallInt::try_from(value_ptr as SqlLen) else {
        post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
        return SQL_ERROR;
    };

    let is_application = kind.is_application();
    let record_info = state
        .record(record_number)
        .map(|r| (r.concise_type, r.precision));
    if let Some((SQL_C_NUMERIC | SQL_DECIMAL, precision)) = record_info
        && (scale > precision || (!is_application && scale < 0))
    {
        error!(
            scale,
            precision, "SQLSetDescFieldW: invalid SQL_C_NUMERIC scale"
        );
        post_diag(state, ERR_INVALID_PRECISION_OR_SCALE);
        return SQL_ERROR;
    }

    write_record_field(state, record_number, |r| {
        r.scale = scale;
        r.explicitly_bound = true;
    })
}

/// `SQL_DESC_DATA_PTR` write (AD only). Re-validates the record's
/// `SQL_C_NUMERIC` precision/scale against whatever is currently stored
/// before accepting the pointer, matching msodbcsql's final
/// `CheckADDescRecConsistency` pass at bind time (`sqlcdesc.cpp:11380-11394`).
/// `set_precision`/`set_scale` only validate against the type stored *at the
/// time each is written*, so an out-of-range precision set before the type
/// changes to `SQL_C_NUMERIC` would otherwise go unnoticed; `DATA_PTR` is
/// the last field mssql-python's binding sequence sets, so this is the
/// natural point to catch it without deferring all the way to execute time.
///
/// Deliberately unconditional on whether `value_ptr` is null (an unbind).
/// `CheckADDescRecConsistency` has an early `rgbValue == NOT_BOUND` (i.e.
/// null) return, but msodbcsql's actual `SetADField` caller for
/// `SQL_DESC_DATA_PTR` (`sqlcdesc.cpp:4219-4235`) defeats that shortcut on
/// purpose: it forces `rgbValue` to a non-null sentinel before calling the
/// check, and only assigns the real (possibly null) requested value if the
/// check passes — so msodbcsql validates precision/scale on every
/// `SQL_DESC_DATA_PTR` write, bind *or* unbind, matching this
/// implementation. `NOT_BOUND`'s early return is real, but it is only ever
/// reachable from the whole-descriptor sweep at execute time
/// (`CheckADDescConsistency`, over each record's live `rgbValue`), a
/// different call site skipping records nothing is currently bound to —
/// not from a single `SQLSetDescField(SQL_DESC_DATA_PTR, ...)` call.
pub(super) fn set_data_ptr(
    state: &mut DescState,
    record_number: SqlSmallInt,
    value_ptr: SqlPointer,
) -> SqlReturn {
    let record_info = state
        .record(record_number)
        .map(|r| (r.concise_type, r.precision, r.scale));
    if let Some((SQL_C_NUMERIC, precision, scale)) = record_info
        && (!(1..=SQL_PREC_NUMERIC).contains(&precision) || scale > precision)
    {
        error!(
            precision,
            scale,
            "SQLSetDescFieldW: SQL_DESC_DATA_PTR set with an inconsistent SQL_C_NUMERIC precision/scale"
        );
        post_diag(state, ERR_INVALID_PRECISION_OR_SCALE);
        return SQL_ERROR;
    }
    write_record_field(state, record_number, |r| {
        r.data_ptr = value_ptr;
        r.data_bound = true;
    })
}

/// `SQL_DESC_NAME` write (IPD only — the only kind `classify_field` marks
/// this field writable for). `buffer_length` is in bytes, or `SQL_NTS` for
/// NUL-terminated input, matching ODBC's general character-input rule.
fn set_name(
    state: &mut DescState,
    record_number: SqlSmallInt,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> SqlReturn {
    let Some(name) = read_descriptor_string(state, value_ptr, buffer_length) else {
        return SQL_ERROR;
    };
    write_record_field(state, record_number, |r| r.name = name)
}

/// Reads a character descriptor field's value. `buffer_length` is in bytes, or
/// `SQL_NTS` for NUL-terminated input, matching ODBC's general character-input
/// rule. `None` means a diagnostic has already been posted.
fn read_descriptor_string(
    state: &mut DescState,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> Option<String> {
    // Unlike a connection string or catalog wildcard, a null buffer has no
    // valid meaning here — reject it before it ever reaches `read_utf16` (an
    // `unsafe fn` that dereferences the pointer unconditionally). A null
    // `Value` is genuine application input, not something the Driver Manager
    // filters out: verified against this exact call sequence, an unchecked
    // null crashes the process with a non-unwinding access-violation abort
    // that `ffi_entry!`'s `catch_unwind` cannot intercept.
    if value_ptr.is_null() {
        error!("SQLSetDescFieldW: character descriptor field value_ptr is null");
        post_diag(state, ERR_INVALID_NULL_POINTER);
        return None;
    }

    let ptr = value_ptr as *const SqlWChar;
    if buffer_length == SqlInteger::from(SQL_NTS) {
        return Some(unsafe { read_utf16(ptr, SQL_NTS) });
    }
    let Ok(byte_len) = usize::try_from(buffer_length) else {
        post_diag(state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
        return None;
    };
    let Ok(char_len) = SqlSmallInt::try_from(byte_len / size_of::<SqlWChar>()) else {
        post_diag(state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
        return None;
    };
    Some(unsafe { read_utf16(ptr, char_len) })
}

/// A writable user-type name write (IPD only). Reads the string under the
/// same rules as [`set_name`], then stores it in the record's boxed identity.
///
/// Only the type name is required on the wire; an application that leaves the
/// catalog and schema unset lets the server resolve the type against the
/// current database and default schema.
fn set_user_type_name(
    state: &mut DescState,
    field: SqlUSmallInt,
    record_number: SqlSmallInt,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
) -> SqlReturn {
    let Some(value) = read_descriptor_string(state, value_ptr, buffer_length) else {
        return SQL_ERROR;
    };
    write_record_field(state, record_number, |r| {
        let names = Arc::make_mut(r.udt_names.get_or_insert_with(Default::default));
        // Claim only the part written. Catalog and schema are shared aliases;
        // UDT and TVP type names have separate storage.
        match field {
            SQL_CA_SS_UDT_CATALOG_NAME | SQL_CA_SS_CATALOG_NAME => {
                names.catalog = value;
                r.udt_name_claimed.catalog = true;
            }
            SQL_CA_SS_UDT_SCHEMA_NAME | SQL_CA_SS_SCHEMA_NAME => {
                names.schema = value;
                r.udt_name_claimed.schema = true;
            }
            SQL_CA_SS_UDT_TYPE_NAME => {
                names.type_name = value;
                r.udt_name_claimed.type_name = true;
            }
            SQL_CA_SS_TYPE_NAME => {
                names.tvp_type_name = value;
                r.udt_name_claimed.tvp_type_name = true;
            }
            SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME => names.assembly_type_name = value,
            // `set_record_field` routes only the fields above here.
            _ => debug_assert!(false, "unexpected user-type name field {field}"),
        }
    })
}

/// `SQL_DESC_UNNAMED` write (IPD only — `classify_field` marks it read-only
/// everywhere else). The field is derived from `name` on read rather than
/// stored separately, but `SQL_UNNAMED` is a valid write that clears the
/// parameter name; any other value is rejected. Matches the ODBC reference
/// (*"A driver returns SQLSTATE HY091 ... if an application attempts to set
/// the SQL_DESC_UNNAMED field of an IPD to SQL_NAMED"*) and msodbcsql's
/// `SetIPDField` (`sqlcdesc.cpp:4873-4884`).
fn set_unnamed(
    state: &mut DescState,
    record_number: SqlSmallInt,
    value_ptr: SqlPointer,
) -> SqlReturn {
    if value_ptr as SqlLen != SQL_UNNAMED {
        error!("SQLSetDescFieldW: SQL_DESC_UNNAMED only accepts SQL_UNNAMED");
        post_diag(state, ERR_INVALID_DESCRIPTOR_FIELD);
        return SQL_ERROR;
    }
    write_record_field(state, record_number, |r| r.name.clear())
}

/// `SQL_DESC_PARAMETER_TYPE` write (IPD only). Validated against the three
/// ODBC 3.x `SQL_PARAM_*` values this driver can act on — an arbitrary
/// `SqlSmallInt` that merely fits the wire width (e.g. `9999`) is not a
/// real parameter type and must not be stored as though it were.
///
/// Two deliberate divergences from msodbcsql's `SetIPDField`
/// (`sqlcdesc.cpp:4855-4870`), neither exercised by an e2e parity test:
/// msodbcsql returns `HY092` here, not `HY105` (this crate's choice is the
/// more specific SQLSTATE the ODBC reference itself documents for this
/// field); and msodbcsql also accepts `SQL_PARAM_INPUT_OUTPUT_STREAM` /
/// `SQL_PARAM_OUTPUT_STREAM`, both valid per the reference — rejected here
/// since this driver has no streamed-parameter support to back them.
fn set_parameter_type(
    state: &mut DescState,
    record_number: SqlSmallInt,
    value_ptr: SqlPointer,
) -> SqlReturn {
    let Ok(requested) = SqlSmallInt::try_from(value_ptr as SqlLen) else {
        post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
        return SQL_ERROR;
    };
    if !matches!(
        requested,
        SQL_PARAM_INPUT | SQL_PARAM_INPUT_OUTPUT | SQL_PARAM_OUTPUT
    ) {
        error!(
            requested,
            "SQLSetDescFieldW: invalid SQL_DESC_PARAMETER_TYPE"
        );
        post_diag(state, ERR_INVALID_PARAMETER_TYPE);
        return SQL_ERROR;
    }
    write_record_field(state, record_number, |r| r.parameter_type = requested)
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;
    use crate::api::get_desc_field::sql_get_desc_field_w;
    use crate::api::odbc_types::{
        SQL_ATTR_APP_PARAM_DESC, SQL_ATTR_APP_ROW_DESC, SQL_C_CHAR, SQL_C_LONG, SQL_C_TYPE_DATE,
        SQL_C_TYPE_TIMESTAMP, SQL_C_WCHAR, SQL_CA_SS_CATALOG_NAME, SQL_DECIMAL, SQL_INTEGER,
        SQL_INTERVAL_YEAR, SQL_INVALID_HANDLE, SQL_NAMED, SQL_NULL_HANDLE, SQL_NUMERIC,
        SQL_TYPE_DATE, SqlNumericStruct,
    };
    use crate::api::set_stmt_attr::{sql_get_stmt_attr_w, sql_set_stmt_attr_w};
    use crate::api::sqlstate::ERR_FUNCTION_SEQUENCE;
    use crate::error::diag::DiagRecord;
    use crate::handles::stmt::STMT_STATE_FETCH_IN_PROGRESS;
    use crate::handles::{DescHandle, StmtHandle, handle_from_raw};
    use crate::test_support::TestHandles;
    use crate::test_support::assert_last_diag;

    // `SQL_DESC_*` field-identifier constants are `SqlUSmallInt`-typed (shared
    // with `SQLColAttributeW`'s unsigned `FieldIdentifier`), but
    // `SQLGetDescFieldW`/`SQLSetDescFieldW`'s `FieldIdentifier` is signed per
    // the ODBC prototype. Every real field id is small and non-negative, so
    // this is a lossless, compile-time-constant retyping done once per name
    // here rather than a cast at every call site below.
    const SQL_DESC_TYPE: SqlSmallInt = crate::api::odbc_types::SQL_DESC_TYPE as SqlSmallInt;
    const SQL_DESC_CONCISE_TYPE: SqlSmallInt =
        crate::api::odbc_types::SQL_DESC_CONCISE_TYPE as SqlSmallInt;
    const SQL_DESC_COUNT: SqlSmallInt = crate::api::odbc_types::SQL_DESC_COUNT as SqlSmallInt;
    const SQL_DESC_ALLOC_TYPE: SqlSmallInt =
        crate::api::odbc_types::SQL_DESC_ALLOC_TYPE as SqlSmallInt;
    const SQL_DESC_PRECISION: SqlSmallInt =
        crate::api::odbc_types::SQL_DESC_PRECISION as SqlSmallInt;
    const SQL_DESC_SCALE: SqlSmallInt = crate::api::odbc_types::SQL_DESC_SCALE as SqlSmallInt;
    const SQL_DESC_LENGTH: SqlSmallInt = crate::api::odbc_types::SQL_DESC_LENGTH as SqlSmallInt;
    const SQL_DESC_DATA_PTR: SqlSmallInt = crate::api::odbc_types::SQL_DESC_DATA_PTR as SqlSmallInt;
    const SQL_DESC_ARRAY_SIZE: SqlSmallInt =
        crate::api::odbc_types::SQL_DESC_ARRAY_SIZE as SqlSmallInt;
    const SQL_DESC_ARRAY_STATUS_PTR: SqlSmallInt =
        crate::api::odbc_types::SQL_DESC_ARRAY_STATUS_PTR as SqlSmallInt;
    const SQL_DESC_ROWS_PROCESSED_PTR: SqlSmallInt =
        crate::api::odbc_types::SQL_DESC_ROWS_PROCESSED_PTR as SqlSmallInt;
    const SQL_DESC_DATETIME_INTERVAL_CODE: SqlSmallInt =
        crate::api::odbc_types::SQL_DESC_DATETIME_INTERVAL_CODE as SqlSmallInt;
    const SQL_DESC_NAME: SqlSmallInt = crate::api::odbc_types::SQL_DESC_NAME as SqlSmallInt;
    const SQL_DESC_UNNAMED: SqlSmallInt = crate::api::odbc_types::SQL_DESC_UNNAMED as SqlSmallInt;
    const SQL_DESC_PARAMETER_TYPE: SqlSmallInt =
        crate::api::odbc_types::SQL_DESC_PARAMETER_TYPE as SqlSmallInt;

    fn desc_diags(handle: SqlHandle) -> Vec<DiagRecord> {
        let desc = unsafe { handle_from_raw::<DescHandle>(handle) };
        desc.inner.lock().unwrap().diag_records.clone()
    }

    fn get_small_int(handle: SqlHandle, record: SqlSmallInt, field: SqlSmallInt) -> SqlSmallInt {
        let mut value: SqlSmallInt = -1;
        let ret = unsafe {
            sql_get_desc_field_w(
                handle,
                record,
                field,
                &mut value as *mut SqlSmallInt as SqlPointer,
                0,
                ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_SUCCESS, "GET failed reading back field {field}");
        value
    }

    fn get_ulen(handle: SqlHandle, record: SqlSmallInt, field: SqlSmallInt) -> SqlULen {
        let mut value: SqlULen = 0;
        let ret = unsafe {
            sql_get_desc_field_w(
                handle,
                record,
                field,
                &mut value as *mut SqlULen as SqlPointer,
                0,
                ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_SUCCESS, "GET failed reading header field {field}");
        value
    }

    #[test]
    fn set_desc_field_null_handle_returns_invalid_handle() {
        let ret =
            unsafe { sql_set_desc_field_w(SQL_NULL_HANDLE, 1, SQL_DESC_TYPE, ptr::null_mut(), 0) };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    /// A descriptor field this driver accepts on `SQLSetDescField` must also
    /// read back through `SQLGetDescField`: `classify_field` gates both, so a
    /// field added to one side only leaves `record_field_value` out of sync
    /// and trips its `debug_assert`. msodbcsql returns all of these from its
    /// own getter (`sqlcdesc.cpp:7337-7361`).
    #[test]
    fn udt_name_fields_round_trip_through_get_desc_field() {
        let h = TestHandles::with_env_dbc_stmt();
        let ipd = h.ipd();
        for (field, expected) in [
            (SQL_CA_SS_UDT_CATALOG_NAME, "mydb"),
            (SQL_CA_SS_UDT_SCHEMA_NAME, "dbo"),
            (SQL_CA_SS_UDT_TYPE_NAME, "Point"),
            (SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME, "MyAsm, Version=1.0.0.0"),
        ] {
            let field = field as SqlSmallInt;
            let mut value: Vec<u16> = expected.encode_utf16().chain(std::iter::once(0)).collect();
            let ret = unsafe {
                sql_set_desc_field_w(
                    ipd,
                    1,
                    field,
                    value.as_mut_ptr() as SqlPointer,
                    SqlInteger::from(SQL_NTS),
                )
            };
            assert_eq!(ret, SQL_SUCCESS, "SET failed for field {field}");

            let mut buf = [0u16; 64];
            let mut text_len: SqlInteger = 0;
            let ret = unsafe {
                sql_get_desc_field_w(
                    ipd,
                    1,
                    field,
                    buf.as_mut_ptr() as SqlPointer,
                    (buf.len() * size_of::<u16>()) as SqlInteger,
                    &mut text_len,
                )
            };
            assert_eq!(ret, SQL_SUCCESS, "GET failed for field {field}");
            let chars = text_len as usize / size_of::<u16>();
            assert_eq!(String::from_utf16_lossy(&buf[..chars]), expected);
        }
    }

    /// Catalog and schema aliases share storage; TVP and UDT type names do not.
    #[test]
    fn tvp_and_udt_name_fields_share_catalog_schema_but_not_type() {
        let h = TestHandles::with_env_dbc_stmt();
        let ipd = h.ipd();

        // Catalog/schema aliases are shared, but the distinct type names are
        // independently writable on the same record.
        for (field, value) in [
            (SQL_CA_SS_UDT_CATALOG_NAME, "mydb"),
            (SQL_CA_SS_SCHEMA_NAME, "sales"),
            (SQL_CA_SS_TYPE_NAME, "OrderList"),
            (SQL_CA_SS_UDT_TYPE_NAME, "Point"),
        ] {
            let mut buf: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
            let ret = unsafe {
                sql_set_desc_field_w(
                    ipd,
                    1,
                    field as SqlSmallInt,
                    buf.as_mut_ptr() as SqlPointer,
                    SqlInteger::from(SQL_NTS),
                )
            };
            assert_eq!(ret, SQL_SUCCESS, "SET failed for type-name field {field}");
        }

        // Read each alias through its own spelling.
        for (field, expected) in [
            (SQL_CA_SS_CATALOG_NAME, "mydb"),
            (SQL_CA_SS_UDT_CATALOG_NAME, "mydb"),
            (SQL_CA_SS_SCHEMA_NAME, "sales"),
            (SQL_CA_SS_UDT_SCHEMA_NAME, "sales"),
            (SQL_CA_SS_TYPE_NAME, "OrderList"),
            (SQL_CA_SS_UDT_TYPE_NAME, "Point"),
        ] {
            let mut out = [0u16; 64];
            let mut text_len: SqlInteger = 0;
            let ret = unsafe {
                sql_get_desc_field_w(
                    ipd,
                    1,
                    field as SqlSmallInt,
                    out.as_mut_ptr() as SqlPointer,
                    (out.len() * size_of::<u16>()) as SqlInteger,
                    &mut text_len,
                )
            };
            assert_eq!(ret, SQL_SUCCESS, "GET failed for field {field}");
            let chars = text_len as usize / size_of::<u16>();
            assert_eq!(
                String::from_utf16_lossy(&out[..chars]),
                expected,
                "field {field}"
            );
        }
    }

    #[test]
    fn tvp_and_udt_catalog_fields_write_the_shared_catalog_name() {
        let h = TestHandles::with_env_dbc_stmt();
        let initial: Vec<u16> = "initial".encode_utf16().chain(std::iter::once(0)).collect();
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.ipd(),
                    1,
                    SQL_CA_SS_UDT_CATALOG_NAME as SqlSmallInt,
                    initial.as_ptr() as SqlPointer,
                    SqlInteger::from(SQL_NTS),
                )
            },
            SQL_SUCCESS
        );

        let replacement: Vec<u16> = "replacement"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.ipd(),
                    1,
                    SQL_CA_SS_CATALOG_NAME as SqlSmallInt,
                    replacement.as_ptr() as SqlPointer,
                    SqlInteger::from(SQL_NTS),
                )
            },
            SQL_SUCCESS
        );

        let mut out = [0u16; 32];
        let mut text_length = 0;
        for field in [SQL_CA_SS_CATALOG_NAME, SQL_CA_SS_UDT_CATALOG_NAME] {
            assert_eq!(
                unsafe {
                    sql_get_desc_field_w(
                        h.ipd(),
                        1,
                        field as SqlSmallInt,
                        out.as_mut_ptr() as SqlPointer,
                        (out.len() * size_of::<u16>()) as SqlInteger,
                        &mut text_length,
                    )
                },
                SQL_SUCCESS
            );
            let chars = text_length as usize / size_of::<u16>();
            assert_eq!(String::from_utf16_lossy(&out[..chars]), "replacement");
        }
    }

    /// The assembly-qualified name never reaches the wire, so writing it is not
    /// the application claiming the type's identity. Treating it as a claim
    /// froze a server-auto-filled name in place: `SQLPrepare` would not clear
    /// it and `refine_ipd` would not replace it, so a later statement could be
    /// executed against the previous statement's type.
    #[test]
    fn writing_the_assembly_name_does_not_claim_a_server_supplied_identity() {
        let h = TestHandles::with_env_dbc_stmt();
        let ipd = h.ipd();
        let desc = unsafe { handle_from_raw::<DescHandle>(ipd) };
        {
            let mut state = desc.inner.lock().unwrap();
            state.set_record_count(1, crate::handles::desc::DescKind::ImpParam);
            let record = state.record_mut(1).unwrap();
            record.udt_names = Some(Arc::new(crate::handles::desc::UdtNames {
                type_name: "hierarchyid".to_string(),
                ..Default::default()
            }));
            record.udt_name_claimed = Default::default();
        }

        let mut value: Vec<u16> = "MyAsm".encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            sql_set_desc_field_w(
                ipd,
                1,
                SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME as SqlSmallInt,
                value.as_mut_ptr() as SqlPointer,
                SqlInteger::from(SQL_NTS),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert!(
            !desc.inner.lock().unwrap().records[0]
                .udt_name_claimed
                .type_name,
            "the identity is still the server's, so it must stay replaceable"
        );

        // A wire-relevant part is a claim, and does stop the refresh.
        let mut value: Vec<u16> = "Point".encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            sql_set_desc_field_w(
                ipd,
                1,
                SQL_CA_SS_UDT_TYPE_NAME as SqlSmallInt,
                value.as_mut_ptr() as SqlPointer,
                SqlInteger::from(SQL_NTS),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert!(
            desc.inner.lock().unwrap().records[0]
                .udt_name_claimed
                .type_name
        );
    }

    /// The exact sequence `mssql-python`'s `ddbc_bindings.cpp` runs for a
    /// `SQL_C_NUMERIC` input parameter (`BindParameters`, lines 1003-1048):
    /// `SQLGetStmtAttr(APP_PARAM_DESC)` then four `SQLSetDescField` calls on
    /// record 1, in this order. This is the regression anchor for AB#47297.
    #[test]
    fn mssql_python_numeric_parameter_sequence_succeeds() {
        let h = TestHandles::with_env_dbc_stmt();

        let mut hdesc: SqlHandle = SQL_NULL_HANDLE;
        let ret = unsafe {
            sql_get_stmt_attr_w(
                h.stmt,
                SQL_ATTR_APP_PARAM_DESC,
                &mut hdesc as *mut SqlHandle as SqlPointer,
                0,
                ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(
            hdesc,
            h.apd(),
            "SQLGetStmtAttr must return the implicit APD"
        );

        let ret = unsafe {
            sql_set_desc_field_w(
                hdesc,
                1,
                SQL_DESC_TYPE,
                SQL_C_NUMERIC as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS, "SQL_DESC_TYPE");

        let ret =
            unsafe { sql_set_desc_field_w(hdesc, 1, SQL_DESC_PRECISION, 10isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS, "SQL_DESC_PRECISION");

        let ret =
            unsafe { sql_set_desc_field_w(hdesc, 1, SQL_DESC_SCALE, 2isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS, "SQL_DESC_SCALE");

        let mut numeric_buf: SqlNumericStruct = SqlNumericStruct::default();
        let ret = unsafe {
            sql_set_desc_field_w(
                hdesc,
                1,
                SQL_DESC_DATA_PTR,
                &mut numeric_buf as *mut SqlNumericStruct as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS, "SQL_DESC_DATA_PTR");

        // Every field is readable back through SQLGetDescFieldW afterward.
        assert_eq!(
            get_small_int(hdesc, 1, SQL_DESC_CONCISE_TYPE),
            SQL_C_NUMERIC
        );
        assert_eq!(get_small_int(hdesc, 1, SQL_DESC_PRECISION), 10);
        assert_eq!(get_small_int(hdesc, 1, SQL_DESC_SCALE), 2);
        let mut data_ptr: SqlPointer = ptr::null_mut();
        let ret = unsafe {
            sql_get_desc_field_w(
                hdesc,
                1,
                SQL_DESC_DATA_PTR,
                &mut data_ptr as *mut SqlPointer as SqlPointer,
                0,
                ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(
            data_ptr,
            &mut numeric_buf as *mut SqlNumericStruct as SqlPointer
        );
    }

    #[test]
    fn changing_apd_type_to_numeric_resets_defaults_and_unbinds_data() {
        let h = TestHandles::with_env_dbc_stmt();
        let mut old_value = 7i32;

        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.apd(),
                    1,
                    SQL_DESC_TYPE,
                    SQL_C_LONG as isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.apd(),
                    1,
                    SQL_DESC_DATA_PTR,
                    &mut old_value as *mut i32 as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.apd(),
                    1,
                    SQL_DESC_TYPE,
                    SQL_C_NUMERIC as isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );

        let desc = unsafe { handle_from_raw::<DescHandle>(h.apd()) };
        let state = desc.inner.lock().unwrap();
        let record = state.record(1).unwrap();
        assert!(record.data_ptr.is_null());
        assert!(!record.data_bound);
        assert_eq!(record.precision, SQL_PREC_NUMERIC);
        assert_eq!(record.scale, 0);
    }

    // msodbcsql's SQL_DESC_TYPE handler resets `rgbValue`/defaults for every
    // `ObjectType == SQL_HANDLE_AD` record (`sqlcdesc.cpp:1736-1740`), and
    // that one object type covers the ARD exactly as it does the APD
    // (`sqlsrv.h:542`) -- retyping an already-bound fetch column through the
    // ARD unbinds it too, the same as retyping a bound parameter through the
    // APD.
    #[test]
    fn changing_ard_type_to_numeric_resets_defaults_and_unbinds_data() {
        let h = TestHandles::with_env_dbc_stmt();
        let mut old_value = 7i32;

        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.ard(),
                    1,
                    SQL_DESC_TYPE,
                    SQL_C_LONG as isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.ard(),
                    1,
                    SQL_DESC_DATA_PTR,
                    &mut old_value as *mut i32 as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.ard(),
                    1,
                    SQL_DESC_TYPE,
                    SQL_C_NUMERIC as isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );

        let desc = unsafe { handle_from_raw::<DescHandle>(h.ard()) };
        let state = desc.inner.lock().unwrap();
        let record = state.record(1).unwrap();
        assert!(record.data_ptr.is_null());
        assert!(!record.data_bound);
        assert_eq!(record.precision, SQL_PREC_NUMERIC);
        assert_eq!(record.scale, 0);
    }

    // A type write applies `SetTypeDefaults` without zeroing first, unlike a
    // bind: untouched fields keep their earlier values.
    #[test]
    fn type_write_on_apd_applies_type_defaults_without_zeroing() {
        let h = TestHandles::with_env_dbc_stmt();
        let set = |field: SqlSmallInt, value: isize| {
            assert_eq!(
                unsafe { sql_set_desc_field_w(h.apd(), 1, field, value as SqlPointer, 0) },
                SQL_SUCCESS
            );
        };
        let seed = || {
            set(SQL_DESC_TYPE, SQL_C_LONG as isize);
            set(SQL_DESC_LENGTH as SqlSmallInt, 10);
            set(SQL_DESC_PRECISION, 5);
            set(SQL_DESC_SCALE, 2);
        };
        let lps = || {
            let desc = unsafe { handle_from_raw::<DescHandle>(h.apd()) };
            let state = desc.inner.lock().unwrap();
            let r = state.record(1).unwrap();
            (r.length, r.precision, r.scale)
        };

        seed();
        set(SQL_DESC_TYPE, SQL_C_TYPE_TIMESTAMP as isize);
        assert_eq!(lps(), (10, 7, 7));
        set(SQL_DESC_TYPE, SQL_C_TYPE_DATE as isize);
        assert_eq!(lps(), (10, 0, 0));

        seed();
        set(SQL_DESC_TYPE, SQL_C_CHAR as isize);
        assert_eq!(lps(), (1, 1, 2));
    }

    // Same as above, but through an explicitly allocated descriptor
    // associated as the ARD via `SQL_ATTR_APP_ROW_DESC`, since `DescKind::Ad`
    // is the kind such a descriptor carries regardless of which role it's
    // currently plugged into -- this is the exact reproduction from PR #521
    // review thread PRRT_kwDOPLFXwM6gzXDQ.
    #[test]
    fn changing_explicit_desc_type_to_numeric_unbinds_data_when_used_as_ard() {
        let mut h = TestHandles::with_env_dbc_stmt();
        let desc = h.alloc_explicit_desc();
        assert_eq!(
            unsafe { sql_set_stmt_attr_w(h.stmt, SQL_ATTR_APP_ROW_DESC, desc as SqlPointer, 0) },
            SQL_SUCCESS
        );

        let mut old_value = 7i32;
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(desc, 1, SQL_DESC_TYPE, SQL_C_LONG as isize as SqlPointer, 0)
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    desc,
                    1,
                    SQL_DESC_DATA_PTR,
                    &mut old_value as *mut i32 as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    desc,
                    1,
                    SQL_DESC_TYPE,
                    SQL_C_NUMERIC as isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );

        let desc_handle = unsafe { handle_from_raw::<DescHandle>(desc) };
        let state = desc_handle.inner.lock().unwrap();
        let record = state.record(1).unwrap();
        assert!(record.data_ptr.is_null());
        assert!(!record.data_bound);
    }

    fn set_fetch_in_progress(stmt: SqlHandle, on: bool) {
        let stmt = unsafe { handle_from_raw::<crate::handles::StmtHandle>(stmt) };
        let mut s = stmt.inner.lock().unwrap();
        if on {
            s.set_state(STMT_STATE_FETCH_IN_PROGRESS);
        } else {
            s.clear_state(STMT_STATE_FETCH_IN_PROGRESS);
        }
    }

    fn set_long_type(handle: SqlHandle) -> SqlReturn {
        unsafe {
            sql_set_desc_field_w(
                handle,
                1,
                SQL_DESC_TYPE,
                SQL_C_LONG as isize as SqlPointer,
                0,
            )
        }
    }

    #[test]
    fn writes_to_the_implicit_ard_are_refused_while_a_fetch_is_in_progress() {
        let h = TestHandles::with_env_dbc_stmt();
        set_fetch_in_progress(h.stmt, true);
        assert_eq!(set_long_type(h.ard()), SQL_ERROR);
        assert_last_diag(&desc_diags(h.ard()), ERR_FUNCTION_SEQUENCE);
        assert_eq!(
            unsafe {
                crate::api::set_desc_rec::sql_set_desc_rec(
                    h.ard(),
                    1,
                    SQL_C_LONG,
                    0,
                    4,
                    0,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            SQL_ERROR
        );
        assert_last_diag(&desc_diags(h.ard()), ERR_FUNCTION_SEQUENCE);
        assert_eq!(set_long_type(h.apd()), SQL_SUCCESS);

        set_fetch_in_progress(h.stmt, false);
        assert_eq!(set_long_type(h.ard()), SQL_SUCCESS);
        assert!(desc_diags(h.ard()).is_empty());
    }

    #[test]
    fn writes_to_an_explicit_ard_are_refused_while_a_fetch_is_in_progress() {
        let mut h = TestHandles::with_env_dbc_stmt();
        let desc = h.alloc_explicit_desc();
        assert_eq!(
            unsafe { sql_set_stmt_attr_w(h.stmt, SQL_ATTR_APP_ROW_DESC, desc as SqlPointer, 0) },
            SQL_SUCCESS
        );
        set_fetch_in_progress(h.stmt, true);
        assert_eq!(set_long_type(desc), SQL_ERROR);
        assert_last_diag(&desc_diags(desc), ERR_FUNCTION_SEQUENCE);
        // The implicit ARD is no longer the one the fetch reads through.
        assert_eq!(set_long_type(h.ard()), SQL_SUCCESS);
    }

    #[test]
    fn writes_to_a_shared_explicit_ard_are_refused_while_a_sibling_statement_fetches() {
        let mut h = TestHandles::with_env_dbc_stmt();
        let desc = h.alloc_explicit_desc();
        let sibling = h.alloc_extra_stmt();
        for stmt in [h.stmt, sibling] {
            assert_eq!(
                unsafe { sql_set_stmt_attr_w(stmt, SQL_ATTR_APP_ROW_DESC, desc as SqlPointer, 0) },
                SQL_SUCCESS
            );
        }
        set_fetch_in_progress(sibling, true);
        assert_eq!(set_long_type(desc), SQL_ERROR);
        assert_last_diag(&desc_diags(desc), ERR_FUNCTION_SEQUENCE);
        set_fetch_in_progress(sibling, false);
        assert_eq!(set_long_type(desc), SQL_SUCCESS);
        assert_eq!(h.free_extra_stmt(sibling), SQL_SUCCESS);
    }

    #[test]
    fn an_explicit_descriptor_used_only_as_apd_stays_writable_during_a_fetch() {
        let mut h = TestHandles::with_env_dbc_stmt();
        let desc = h.alloc_explicit_desc();
        assert_eq!(
            unsafe { sql_set_stmt_attr_w(h.stmt, SQL_ATTR_APP_PARAM_DESC, desc as SqlPointer, 0) },
            SQL_SUCCESS
        );
        set_fetch_in_progress(h.stmt, true);
        assert_eq!(set_long_type(desc), SQL_SUCCESS);
    }

    #[test]
    fn set_desc_field_count_grows_and_shrinks() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret =
            unsafe { sql_set_desc_field_w(h.apd(), 0, SQL_DESC_COUNT, 3isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.apd(), 0, SQL_DESC_COUNT), 3);

        let ret =
            unsafe { sql_set_desc_field_w(h.apd(), 0, SQL_DESC_COUNT, 1isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.apd(), 0, SQL_DESC_COUNT), 1);

        let ret = unsafe {
            sql_get_desc_field_w(
                h.apd(),
                2,
                SQL_DESC_TYPE,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
            )
        };
        assert_eq!(ret, crate::api::odbc_types::SQL_NO_DATA);
    }

    #[test]
    fn set_desc_field_grows_count_implicitly_on_record_write() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.apd(),
                3,
                SQL_DESC_TYPE,
                SQL_C_LONG as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.apd(), 0, SQL_DESC_COUNT), 3);
        // Records 1-2 exist with default values, not left as gaps.
        assert_eq!(
            get_small_int(h.apd(), 1, SQL_DESC_CONCISE_TYPE),
            crate::api::odbc_types::SQL_C_DEFAULT
        );
    }

    #[test]
    fn set_desc_field_ird_rejects_type_write_with_hy016() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ird(),
                1,
                SQL_DESC_TYPE,
                SQL_INTEGER as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ird()), ERR_CANNOT_MODIFY_IRD);
    }

    #[test]
    fn set_desc_field_ird_allows_rows_processed_and_array_status_ptr() {
        let h = TestHandles::with_env_dbc_stmt();
        let mut rows: SqlULen = 0;
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ird(),
                0,
                SQL_DESC_ROWS_PROCESSED_PTR,
                &mut rows as *mut SqlULen as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);

        let mut status: SqlUSmallInt = 0;
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ird(),
                0,
                SQL_DESC_ARRAY_STATUS_PTR,
                &mut status as *mut SqlUSmallInt as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
    }

    #[test]
    fn set_desc_field_unknown_field_returns_hy091() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe { sql_set_desc_field_w(h.ard(), 1, 0x7FFF, ptr::null_mut(), 0) };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ard()), ERR_INVALID_DESCRIPTOR_FIELD);
    }

    #[test]
    fn set_desc_field_read_only_field_returns_hy091() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(h.ard(), 0, SQL_DESC_ALLOC_TYPE, 2isize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ard()), ERR_INVALID_DESCRIPTOR_FIELD);
    }

    #[test]
    fn set_desc_field_invalid_record_number_returns_invalid_descriptor_index() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.apd(),
                0,
                SQL_DESC_TYPE,
                SQL_C_LONG as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.apd()), ERR_INVALID_DESCRIPTOR_INDEX);
    }

    #[test]
    fn set_desc_field_invalid_c_type_on_ad_returns_hy003() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret =
            unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_TYPE, 9999isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.apd()), ERR_INVALID_C_DATA_TYPE);
    }

    #[test]
    fn set_desc_field_invalid_sql_type_on_ipd_returns_hy004() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret =
            unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_TYPE, 9999isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ipd()), ERR_INVALID_SQL_DATA_TYPE);
    }

    #[test]
    fn set_desc_field_concise_type_rejects_legacy_datetime_values() {
        // SQL_DESC_CONCISE_TYPE never gets verbose treatment: 9/10/11 remain
        // ambiguous/unsupported there (unlike SQL_DESC_TYPE=9, see below).
        let h = TestHandles::with_env_dbc_stmt();
        for legacy in [9isize, 10, 11] {
            let ret = unsafe {
                sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_CONCISE_TYPE, legacy as SqlPointer, 0)
            };
            assert_eq!(ret, SQL_ERROR, "legacy value {legacy}");
        }
    }

    #[test]
    fn set_desc_field_type_legacy_time_timestamp_values_still_rejected() {
        // Only the true verbose SQL_DATETIME (9) marker gets special
        // handling on SQL_DESC_TYPE; the deprecated 2.x SQL_TIME(10)/
        // SQL_TIMESTAMP(11) concise spellings are not real SQL types this
        // driver recognizes there.
        let h = TestHandles::with_env_dbc_stmt();
        for legacy in [10isize, 11] {
            let ret =
                unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_TYPE, legacy as SqlPointer, 0) };
            assert_eq!(ret, SQL_ERROR, "legacy value {legacy}");
            assert_last_diag(&desc_diags(h.ipd()), ERR_INVALID_SQL_DATA_TYPE);
        }
    }

    /// Regression: verbose `SQL_DESC_TYPE = SQL_DATETIME` on IPD must be
    /// *accepted*, not rejected as ambiguous — it is the standard ODBC way
    /// to bind a DATE/TIME/TIMESTAMP subtype through a descriptor, precisely
    /// because `SQL_DESC_DATETIME_INTERVAL_CODE` disambiguates it (see
    /// `set_type`'s doc comment). Without a prior interval code, though, the
    /// pair is genuinely inconsistent.
    #[test]
    fn set_desc_field_verbose_type_datetime_without_interval_code_is_inconsistent() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_TYPE,
                SQL_DATETIME as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ipd()), ERR_INCONSISTENT_DESCRIPTOR_INFO);
    }

    #[test]
    fn set_desc_field_verbose_type_datetime_derives_concise_from_interval_code() {
        let h = TestHandles::with_env_dbc_stmt();
        let code = SqlSmallInt::try_from(crate::api::odbc_types::SQL_CODE_TIMESTAMP).unwrap();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_DATETIME_INTERVAL_CODE,
                code as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);

        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_TYPE,
                SQL_DATETIME as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(
            get_small_int(h.ipd(), 1, SQL_DESC_CONCISE_TYPE),
            SQL_TYPE_TIMESTAMP
        );
    }

    #[test]
    fn set_desc_field_interval_type_on_ipd_returns_optional_feature_not_implemented() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_TYPE,
                SQL_INTERVAL_YEAR as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(
            &desc_diags(h.ipd()),
            crate::api::sqlstate::ERR_OPTIONAL_FEATURE_NOT_IMPLEMENTED,
        );
    }

    #[test]
    fn set_desc_field_concise_datetime_type_derives_interval_code() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_TYPE,
                SQL_TYPE_DATE as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(
            get_small_int(h.ipd(), 1, SQL_DESC_DATETIME_INTERVAL_CODE),
            SqlSmallInt::try_from(crate::api::odbc_types::SQL_CODE_DATE).unwrap()
        );

        // Changing to a non-datetime type clears the stale interval code.
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_TYPE,
                SQL_INTEGER as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(
            get_small_int(h.ipd(), 1, SQL_DESC_DATETIME_INTERVAL_CODE),
            0
        );
    }

    #[test]
    fn set_desc_field_numeric_precision_out_of_range_returns_hy094() {
        let h = TestHandles::with_env_dbc_stmt();
        unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_TYPE,
                SQL_C_NUMERIC as isize as SqlPointer,
                0,
            )
        };

        for bad in [0isize, -1, 39] {
            let ret = unsafe {
                sql_set_desc_field_w(h.apd(), 1, SQL_DESC_PRECISION, bad as SqlPointer, 0)
            };
            assert_eq!(ret, SQL_ERROR, "precision {bad}");
            assert_last_diag(&desc_diags(h.apd()), ERR_INVALID_PRECISION_OR_SCALE);
        }
    }

    #[test]
    fn set_desc_field_numeric_scale_may_be_negative_but_not_exceed_precision() {
        let h = TestHandles::with_env_dbc_stmt();
        unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_TYPE,
                SQL_C_NUMERIC as isize as SqlPointer,
                0,
            )
        };
        unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_PRECISION, 5isize as SqlPointer, 0) };

        let ret =
            unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_SCALE, 6isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.apd()), ERR_INVALID_PRECISION_OR_SCALE);

        let ret =
            unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_SCALE, (-1isize) as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.apd(), 1, SQL_DESC_SCALE), -1);
    }

    /// `SQL_C_NUMERIC` and `SQL_NUMERIC` share the same value (`2`), so an IPD
    /// record's SQL type can equal the same constant `set_scale` gates its
    /// application-descriptor allowance on. msodbcsql rejects a negative
    /// `SQL_DESC_SCALE` on an IPD `SQL_NUMERIC` record unconditionally
    /// (`CheckSqlPrecScale<FALSE>` reinterprets the scale as unsigned,
    /// `sqlcdesc.cpp:11527-11533`) — only the application-descriptor path
    /// (`CheckADDescRecConsistency`) allows it.
    #[test]
    fn set_desc_field_ipd_numeric_scale_may_not_be_negative() {
        let h = TestHandles::with_env_dbc_stmt();
        unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_TYPE,
                SQL_NUMERIC as isize as SqlPointer,
                0,
            )
        };
        unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_PRECISION, 5isize as SqlPointer, 0) };

        let ret =
            unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_SCALE, (-1isize) as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ipd()), ERR_INVALID_PRECISION_OR_SCALE);

        let ret =
            unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_SCALE, 3isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_SCALE), 3);
    }

    /// `CheckSqlPrecScale<FALSE>` applies the identical unsigned-scale bound
    /// to `SQL_DECIMAL` as it does to `SQL_NUMERIC` (`sqlcdesc.cpp:11527-
    /// 11539`, same `case` block), so an IPD `SQL_DECIMAL` record must reject
    /// a negative `SQL_DESC_SCALE` just like `SQL_NUMERIC` above.
    #[test]
    fn set_desc_field_ipd_decimal_scale_may_not_be_negative() {
        let h = TestHandles::with_env_dbc_stmt();
        unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_TYPE,
                SQL_DECIMAL as isize as SqlPointer,
                0,
            )
        };
        unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_PRECISION, 5isize as SqlPointer, 0) };

        let ret =
            unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_SCALE, (-1isize) as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ipd()), ERR_INVALID_PRECISION_OR_SCALE);

        let ret =
            unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_SCALE, 3isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_SCALE), 3);
    }

    #[test]
    fn set_desc_field_numeric_scale_may_equal_precision() {
        let h = TestHandles::with_env_dbc_stmt();
        unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_TYPE,
                SQL_C_NUMERIC as isize as SqlPointer,
                0,
            )
        };
        unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_PRECISION, 5isize as SqlPointer, 0) };

        let ret =
            unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_SCALE, 5isize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.apd(), 1, SQL_DESC_SCALE), 5);
    }

    #[test]
    fn concurrent_focused_tvp_precision_and_scale_updates_stay_consistent() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        state.vendor_attrs.store_param_focus(1);
        state.tvp_column_bindings.insert(
            1,
            vec![Some(crate::params::BoundParam {
                input_output_type: SQL_PARAM_INPUT,
                c_type: SQL_C_NUMERIC,
                sql_type: SQL_NUMERIC,
                column_size: 10,
                decimal_digits: 2,
                app_datetime_interval_code: None,
                sql_datetime_interval_code: None,
                app_precision: 10,
                app_scale: 2,
                parameter_value_ptr: ptr::null_mut(),
                buffer_length: 0,
                strlen_or_ind_ptr: ptr::null_mut(),
                octet_length_ptr: ptr::null_mut(),
            })],
        );
        drop(state);

        let descriptor = h.apd() as usize;
        for _ in 0..64 {
            {
                let mut state = stmt.inner.lock().unwrap();
                let binding = state
                    .tvp_column_bindings
                    .get_mut(&1)
                    .and_then(|columns| columns.first_mut())
                    .and_then(Option::as_mut)
                    .expect("focused TVP column should be bound");
                binding.app_precision = 10;
                binding.app_scale = 2;
            }

            let barrier = Arc::new(Barrier::new(3));
            let precision_barrier = Arc::clone(&barrier);
            let precision = thread::spawn(move || {
                precision_barrier.wait();
                unsafe {
                    sql_set_desc_field_w(
                        descriptor as SqlHandle,
                        1,
                        SQL_DESC_PRECISION,
                        5isize as SqlPointer,
                        0,
                    )
                }
            });
            let scale_barrier = Arc::clone(&barrier);
            let scale = thread::spawn(move || {
                scale_barrier.wait();
                unsafe {
                    sql_set_desc_field_w(
                        descriptor as SqlHandle,
                        1,
                        SQL_DESC_SCALE,
                        8isize as SqlPointer,
                        0,
                    )
                }
            });
            barrier.wait();

            let results = [precision.join().unwrap(), scale.join().unwrap()];
            assert_eq!(
                results
                    .iter()
                    .filter(|&&result| result == SQL_SUCCESS)
                    .count(),
                1
            );
            assert_eq!(
                results
                    .iter()
                    .filter(|&&result| result == SQL_ERROR)
                    .count(),
                1
            );

            let state = stmt.inner.lock().unwrap();
            let binding = state.tvp_column_bindings[&1][0].unwrap();
            assert!(
                (binding.app_precision, binding.app_scale) == (5, 2)
                    || (binding.app_precision, binding.app_scale) == (10, 8)
            );
        }
    }

    #[test]
    fn focused_tvp_type_change_updates_and_reads_the_child_record() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut original = 7i32;
        {
            let mut state = stmt.inner.lock().unwrap();
            state.vendor_attrs.store_param_focus(1);
            state.tvp_column_bindings.insert(
                1,
                vec![Some(crate::params::BoundParam {
                    input_output_type: SQL_PARAM_INPUT,
                    c_type: SQL_C_NUMERIC,
                    sql_type: SQL_NUMERIC,
                    column_size: 10,
                    decimal_digits: 2,
                    app_datetime_interval_code: None,
                    sql_datetime_interval_code: None,
                    app_precision: 10,
                    app_scale: 2,
                    parameter_value_ptr: (&mut original as *mut i32).cast(),
                    buffer_length: size_of::<i32>() as SqlLen,
                    strlen_or_ind_ptr: ptr::null_mut(),
                    octet_length_ptr: ptr::null_mut(),
                })],
            );
        }

        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.apd(),
                    1,
                    SQL_DESC_TYPE,
                    SQL_C_LONG as isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            get_small_int(h.apd(), 1, SQL_DESC_CONCISE_TYPE as SqlSmallInt),
            SQL_C_LONG
        );
        assert_eq!(get_small_int(h.apd(), 1, SQL_DESC_TYPE), SQL_C_LONG);
        assert_eq!(
            unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_SCALE, 3isize as SqlPointer, 0,) },
            SQL_SUCCESS
        );
        assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_SCALE), 3);
        let state = stmt.inner.lock().unwrap();
        let binding = state.tvp_column_bindings[&1][0].as_ref().unwrap();
        assert_eq!(binding.c_type, SQL_C_LONG);
        assert_eq!(binding.decimal_digits, 3);
        assert!(binding.parameter_value_ptr.is_null());
    }

    #[test]
    fn focused_ipd_writes_never_modify_the_parent_record() {
        use crate::api::exports::SQLSetDescFieldW;
        let h = TestHandles::with_env_dbc_stmt();
        let mut parent_name: Vec<u16> = "parent\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                SQLSetDescFieldW(
                    h.ipd(),
                    1,
                    SQL_DESC_NAME,
                    parent_name.as_mut_ptr().cast(),
                    SqlInteger::from(SQL_NTS),
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);
        let mut child_name: Vec<u16> = "child\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                SQLSetDescFieldW(
                    h.ipd(),
                    1,
                    SQL_DESC_NAME,
                    child_name.as_mut_ptr().cast(),
                    SqlInteger::from(SQL_NTS),
                )
            },
            SQL_ERROR
        );
        let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
        assert_eq!(
            ipd.inner.lock().unwrap().diag_records[0].sql_state,
            *b"HY092"
        );
        child_name = "@child\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                SQLSetDescFieldW(
                    h.ipd(),
                    1,
                    SQL_DESC_NAME,
                    child_name.as_mut_ptr().cast(),
                    SqlInteger::from(SQL_NTS),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            ipd.focused_tvp_record_snapshot(1).unwrap().unwrap().1.name,
            "@child"
        );
        assert_eq!(
            unsafe { SQLSetDescFieldW(h.ipd(), 1, SQL_DESC_NAME, ptr::null_mut(), 0) },
            SQL_SUCCESS
        );
        assert!(
            ipd.focused_tvp_record_snapshot(1)
                .unwrap()
                .unwrap()
                .1
                .name
                .is_empty()
        );
        assert_eq!(
            unsafe {
                SQLSetDescFieldW(
                    h.ipd(),
                    1,
                    SQL_DESC_NAME,
                    child_name.as_mut_ptr().cast(),
                    SqlInteger::from(SQL_NTS),
                )
            },
            SQL_SUCCESS
        );
        for (field, value) in [
            (SQL_DESC_UNNAMED, SQL_UNNAMED),
            (SQL_DESC_PARAMETER_TYPE, SqlLen::from(SQL_PARAM_OUTPUT)),
            (SqlSmallInt::try_from(SQL_DESC_OCTET_LENGTH).unwrap(), 8),
        ] {
            assert_eq!(
                unsafe { SQLSetDescFieldW(h.ipd(), 1, field, value as SqlPointer, 0) },
                SQL_SUCCESS
            );
        }
        assert!(
            ipd.focused_tvp_record_snapshot(1)
                .unwrap()
                .unwrap()
                .1
                .name
                .is_empty()
        );
        assert_eq!(
            get_small_int(h.ipd(), 1, SQL_DESC_PARAMETER_TYPE),
            SQL_PARAM_OUTPUT
        );
        assert_eq!(
            get_small_int(h.ipd(), 1, SQL_DESC_UNNAMED),
            SQL_UNNAMED as SqlSmallInt
        );
        let mut octets: SqlLen = -1;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetDescFieldW(
                    h.ipd(),
                    1,
                    SqlSmallInt::try_from(SQL_DESC_OCTET_LENGTH).unwrap(),
                    (&raw mut octets).cast(),
                    0,
                    ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(octets, 8);
        let state = ipd.inner.lock().unwrap();
        let parent = state.record(1).unwrap();
        assert_eq!(parent.name, "parent");
        assert_eq!(parent.parameter_type, SQL_PARAM_INPUT);
        assert_eq!(parent.octet_length, 0);
    }

    #[test]
    fn focused_datetime_precision_updates_fractional_digits_not_length() {
        for sql_type in [SQL_TYPE_DATE, SQL_TYPE_TIME, SQL_TYPE_TIMESTAMP] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let mut state = stmt.inner.lock().unwrap();
                state.vendor_attrs.store_param_focus(1);
                let mut binding = super::super::set_desc_rec::focused_tvp_initial_binding();
                binding.sql_type = sql_type;
                binding.column_size = 27;
                binding.decimal_digits = 7;
                state.tvp_column_bindings.insert(1, vec![Some(binding)]);
            }
            assert_eq!(
                unsafe {
                    sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_PRECISION, 3isize as SqlPointer, 0)
                },
                SQL_SUCCESS
            );
            assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_PRECISION), 3);
            assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_SCALE), 3);
            assert_eq!(get_ulen(h.ipd(), 1, SQL_DESC_LENGTH), 27);
            assert_eq!(
                unsafe {
                    sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_SCALE, 5isize as SqlPointer, 0)
                },
                SQL_SUCCESS
            );
            assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_PRECISION), 5);
        }
    }

    #[test]
    fn focused_ipd_type_and_precision_writes_update_the_child_sql_binding() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);
        stmt.inner.lock().unwrap().tvp_column_bindings.insert(
            1,
            vec![Some(crate::params::BoundParam {
                input_output_type: SQL_PARAM_INPUT,
                c_type: SQL_C_LONG,
                sql_type: SQL_DECIMAL,
                column_size: 10,
                decimal_digits: 2,
                app_datetime_interval_code: None,
                sql_datetime_interval_code: None,
                app_precision: 0,
                app_scale: 0,
                parameter_value_ptr: ptr::null_mut(),
                buffer_length: 0,
                strlen_or_ind_ptr: ptr::null_mut(),
                octet_length_ptr: ptr::null_mut(),
            })],
        );

        assert_eq!(
            unsafe {
                sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_PRECISION, 12isize as SqlPointer, 0)
            },
            SQL_SUCCESS
        );
        assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_PRECISION), 12);
        assert_eq!(
            stmt.inner.lock().unwrap().tvp_column_bindings[&1][0]
                .unwrap()
                .column_size,
            12
        );

        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.ipd(),
                    1,
                    SQL_DESC_TYPE,
                    SQL_INTEGER as isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            get_small_int(h.ipd(), 1, SQL_DESC_CONCISE_TYPE),
            SQL_INTEGER
        );
        let binding = stmt.inner.lock().unwrap().tvp_column_bindings[&1][0].unwrap();
        assert_eq!(binding.sql_type, SQL_INTEGER);
        assert_eq!(binding.c_type, SQL_C_LONG);
        assert!(
            unsafe { handle_from_raw::<DescHandle>(h.ipd()) }
                .inner
                .lock()
                .unwrap()
                .records
                .is_empty()
        );
    }

    #[test]
    fn focused_ipd_length_write_updates_the_child_sql_binding() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);
        stmt.inner.lock().unwrap().tvp_column_bindings.insert(
            1,
            vec![Some(crate::params::BoundParam {
                input_output_type: SQL_PARAM_INPUT,
                c_type: SQL_C_LONG,
                sql_type: SQL_INTEGER,
                column_size: 10,
                decimal_digits: 0,
                app_datetime_interval_code: None,
                sql_datetime_interval_code: None,
                app_precision: 0,
                app_scale: 0,
                parameter_value_ptr: ptr::null_mut(),
                buffer_length: 0,
                strlen_or_ind_ptr: ptr::null_mut(),
                octet_length_ptr: ptr::null_mut(),
            })],
        );

        assert_eq!(
            unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_LENGTH, 20isize as SqlPointer, 0,) },
            SQL_SUCCESS
        );
        assert_eq!(get_ulen(h.ipd(), 1, SQL_DESC_LENGTH), 20);
        assert_eq!(
            stmt.inner.lock().unwrap().tvp_column_bindings[&1][0]
                .as_ref()
                .unwrap()
                .column_size,
            20
        );
        assert!(
            unsafe { handle_from_raw::<DescHandle>(h.ipd()) }
                .inner
                .lock()
                .unwrap()
                .records
                .is_empty()
        );
    }

    #[test]
    fn focused_apd_length_write_updates_the_child_descriptor_record() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);

        assert_eq!(
            unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_LENGTH, 20isize as SqlPointer, 0) },
            SQL_SUCCESS
        );
        assert_eq!(get_ulen(h.apd(), 1, SQL_DESC_LENGTH as SqlSmallInt), 20);
        assert!(
            unsafe { handle_from_raw::<DescHandle>(h.apd()) }
                .inner
                .lock()
                .unwrap()
                .records
                .is_empty(),
            "focused write must not create an outer APD record"
        );
        assert_eq!(
            stmt.inner.lock().unwrap().tvp_column_overrides[&1][0]
                .as_ref()
                .unwrap()
                .app_length,
            Some(20)
        );
    }

    #[test]
    fn focused_apd_vector_dimension_is_stored_and_unbinds_without_poisoning() {
        use crate::api::odbc_types::{SQL_C_SS_VECTOR, SQL_CA_SS_VECTOR_DIMENSION};
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);
        let set = |field: SqlSmallInt, value: usize| unsafe {
            sql_set_desc_field_w(h.apd(), 1, field, value as SqlPointer, 0)
        };
        assert_eq!(
            set(SQL_DESC_CONCISE_TYPE, SQL_C_SS_VECTOR as usize),
            SQL_SUCCESS
        );
        assert_eq!(set(SQL_DESC_DATA_PTR, 0x1000), SQL_SUCCESS);
        assert_eq!(
            set(SQL_CA_SS_VECTOR_DIMENSION as SqlSmallInt, 6),
            SQL_SUCCESS
        );

        let mut dimension: SqlSmallInt = -1;
        assert_eq!(
            unsafe {
                crate::api::get_desc_field::sql_get_desc_field_w(
                    h.apd(),
                    1,
                    SQL_CA_SS_VECTOR_DIMENSION as SqlSmallInt,
                    (&raw mut dimension).cast(),
                    0,
                    ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(dimension, 6);
        let mut data: SqlPointer = 1usize as SqlPointer;
        assert_eq!(
            unsafe {
                crate::api::get_desc_field::sql_get_desc_field_w(
                    h.apd(),
                    1,
                    SQL_DESC_DATA_PTR,
                    (&raw mut data).cast(),
                    0,
                    ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert!(data.is_null(), "a dimension write unbinds the column");
        assert!(
            stmt.inner.lock().is_ok(),
            "the statement lock must not be poisoned"
        );
    }

    /// The vector size cases measured against msodbcsql 18.7 (registry entry 48).
    /// The limit is on the wire size, so FLOAT16 (two bytes per element on the
    /// wire) accepts twice the client size FLOAT32 does.
    fn assert_ipd_vector_size_aliases(h: &TestHandles, record: SqlSmallInt, base: SqlSmallInt) {
        use crate::api::sqlstate::SQLSTATE_22027;
        let set = |field: SqlSmallInt, value: usize| unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                record,
                field as SqlSmallInt,
                value as SqlPointer,
                0,
            )
        };
        let read = || {
            (
                get_ulen(h.ipd(), record, SQL_DESC_LENGTH),
                get_ulen(h.ipd(), record, SQL_DESC_OCTET_LENGTH as SqlSmallInt),
                get_small_int(h.ipd(), record, SQL_DESC_PRECISION),
            )
        };
        let last_state = || {
            unsafe { handle_from_raw::<DescHandle>(h.ipd()) }
                .inner
                .lock()
                .unwrap()
                .diag_records[0]
                .sql_state
        };
        assert_eq!(read(), (28, 28, 28), "bound records alias the three fields");
        for field in [
            SQL_DESC_LENGTH,
            SQL_DESC_PRECISION,
            SQL_DESC_OCTET_LENGTH as SqlSmallInt,
        ] {
            assert_eq!(set(field, 15), SQL_ERROR, "{field}");
            assert_eq!(last_state(), SQLSTATE_22027);
            assert_eq!(
                read(),
                (28, 28, 28),
                "{field}: an undersized write changes nothing"
            );
            assert_eq!(set(field, 40), SQL_SUCCESS, "{field}");
            assert_eq!(read(), (40, 40, 40), "{field}");
            let float32_largest = 16 + 4 * 1998;
            if base == 1 {
                assert_eq!(set(field, float32_largest), SQL_SUCCESS, "{field}");
                assert_eq!(read(), (8008, 8008, 8008), "{field}");
            }
            let largest = 16 + 4 * if base == 1 { 3996 } else { 1998 };
            assert_eq!(set(field, largest), SQL_ERROR, "{field}");
            assert_eq!(last_state(), SQLSTATE_22027);
            let expected = (
                largest as SqlULen,
                largest as SqlULen,
                largest as SqlSmallInt,
            );
            assert_eq!(read(), expected, "{field}: an over-limit write is kept");
            assert_eq!(set(field, 1_000_000), SQL_ERROR, "{field}");
            assert_eq!(read(), (1_000_000, 1_000_000, 16960), "{field}");
            assert_eq!(set(field, 28), SQL_SUCCESS, "{field}");
        }
    }

    fn bind_vector_parameter(
        h: &TestHandles,
        number: SqlUSmallInt,
        base: SqlSmallInt,
    ) -> SqlReturn {
        use crate::api::odbc_types::{SQL_C_SS_VECTOR, SQL_PARAM_INPUT};
        unsafe {
            crate::api::SQLBindParameter(
                h.stmt,
                number,
                SQL_PARAM_INPUT,
                SQL_C_SS_VECTOR,
                SQL_SS_VECTOR,
                28,
                base,
                0x1000usize as SqlPointer,
                28,
                ptr::null_mut(),
            )
        }
    }

    /// msodbcsql accepts `SQL_CA_SS_VECTOR_DIMENSION` on an IPD record only
    /// when the record's SQL type is `SQL_SS_VECTOR`.
    #[test]
    fn ipd_vector_dimension_is_refused_on_a_non_vector_record() {
        use crate::api::odbc_types::{SQL_C_SLONG, SQL_CA_SS_VECTOR_DIMENSION, SQL_PARAM_INPUT};
        let h = TestHandles::with_env_dbc_stmt();
        unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }.publish_vector_version(2);
        let mut value = 0i32;
        assert_eq!(
            unsafe {
                crate::api::SQLBindParameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    0,
                    0,
                    (&raw mut value).cast(),
                    0,
                    ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(bind_vector_parameter(&h, 2, 0), SQL_SUCCESS);
        let set = |record: SqlSmallInt| unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                record,
                SQL_CA_SS_VECTOR_DIMENSION as SqlSmallInt,
                3usize as SqlPointer,
                0,
            )
        };
        let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };

        assert_eq!(set(1), SQL_ERROR);
        {
            let state = ipd.inner.lock().unwrap();
            assert_eq!(state.diag_records[0].sql_state, *b"HY091");
            assert_eq!(state.records[0].vector_dimension, 0);
        }
        assert_eq!(set(2), SQL_SUCCESS);
        assert_eq!(ipd.inner.lock().unwrap().records[1].vector_dimension, 3);
    }

    #[test]
    fn ipd_vector_size_aliases_match_msodbcsql() {
        for base in [0, 1] {
            let h = TestHandles::with_env_dbc_stmt();
            unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }
                .publish_vector_version(2);
            assert_eq!(bind_vector_parameter(&h, 1, base), SQL_SUCCESS);
            assert_ipd_vector_size_aliases(&h, 1, base);
            let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            assert_eq!(ipd.inner.lock().unwrap().records[0].length, 28);
        }
    }

    #[test]
    fn focused_ipd_vector_size_aliases_match_msodbcsql() {
        for base in [0, 1] {
            let h = TestHandles::with_env_dbc_stmt();
            unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }
                .publish_vector_version(2);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);
            assert_eq!(bind_vector_parameter(&h, 1, base), SQL_SUCCESS);
            assert_ipd_vector_size_aliases(&h, 1, base);
            assert_eq!(
                stmt.inner.lock().unwrap().tvp_column_bindings[&1][0]
                    .as_ref()
                    .unwrap()
                    .column_size,
                28
            );
        }
    }

    #[test]
    fn focused_rebinds_reset_the_application_vector_dimension_only() {
        use crate::api::odbc_types::{SQL_C_SS_VECTOR, SQL_SS_VECTOR, SqlULen};
        use crate::handles::desc::TvpColumnOverrides;
        let h = TestHandles::with_env_dbc_stmt();
        unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }.publish_vector_version(2);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);
        let stale = || {
            stmt.inner.lock().unwrap().tvp_column_overrides.insert(
                1,
                vec![Some(TvpColumnOverrides {
                    app_vector_dimension: Some(6),
                    ipd_vector_dimension: Some(5),
                    ..Default::default()
                })],
            );
        };
        let overrides = || stmt.inner.lock().unwrap().tvp_column_overrides[&1][0].clone();
        let mut indicator: SqlLen = 0;

        stale();
        let rc = unsafe {
            crate::api::SQLBindParameter(
                h.stmt,
                1,
                SQL_PARAM_INPUT,
                SQL_C_SS_VECTOR,
                SQL_SS_VECTOR,
                3 as SqlULen,
                0,
                0x1000usize as SqlPointer,
                32,
                &mut indicator,
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(
            overrides(),
            Some(TvpColumnOverrides {
                ipd_vector_dimension: Some(5),
                ..Default::default()
            })
        );

        stale();
        let rc = unsafe {
            crate::api::SQLSetDescRec(
                h.apd(),
                1,
                SQL_C_SS_VECTOR,
                0,
                32,
                0,
                0,
                0x1000usize as SqlPointer,
                &mut indicator,
                &mut indicator,
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        let overrides = overrides().unwrap();
        assert_eq!(overrides.app_vector_dimension, Some(0));
        assert_eq!(overrides.ipd_vector_dimension, Some(5));
    }

    #[test]
    fn focused_ipd_invalid_type_write_reports_hy004() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);
        stmt.inner.lock().unwrap().tvp_column_bindings.insert(
            1,
            vec![Some(crate::params::BoundParam {
                input_output_type: SQL_PARAM_INPUT,
                c_type: SQL_C_LONG,
                sql_type: SQL_INTEGER,
                column_size: 10,
                decimal_digits: 0,
                app_datetime_interval_code: None,
                sql_datetime_interval_code: None,
                app_precision: 0,
                app_scale: 0,
                parameter_value_ptr: ptr::null_mut(),
                buffer_length: 0,
                strlen_or_ind_ptr: ptr::null_mut(),
                octet_length_ptr: ptr::null_mut(),
            })],
        );

        assert_eq!(
            unsafe { sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_TYPE, 9999isize as SqlPointer, 0,) },
            SQL_ERROR
        );
        assert_last_diag(&desc_diags(h.ipd()), ERR_INVALID_SQL_DATA_TYPE);
        assert_eq!(
            stmt.inner.lock().unwrap().tvp_column_bindings[&1][0]
                .as_ref()
                .unwrap()
                .sql_type,
            SQL_INTEGER
        );
    }

    #[test]
    fn focused_ipd_datetime_code_write_updates_the_child_record() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);
        stmt.inner.lock().unwrap().tvp_column_bindings.insert(
            1,
            vec![Some(crate::params::BoundParam {
                input_output_type: SQL_PARAM_INPUT,
                c_type: SQL_C_TYPE_TIMESTAMP,
                sql_type: crate::api::odbc_types::SQL_TYPE_TIMESTAMP,
                column_size: 27,
                decimal_digits: 7,
                app_datetime_interval_code: None,
                sql_datetime_interval_code: None,
                app_precision: 0,
                app_scale: 0,
                parameter_value_ptr: ptr::null_mut(),
                buffer_length: 0,
                strlen_or_ind_ptr: ptr::null_mut(),
                octet_length_ptr: ptr::null_mut(),
            })],
        );
        let date_code = SqlSmallInt::try_from(crate::api::odbc_types::SQL_CODE_DATE).unwrap();

        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.ipd(),
                    1,
                    SQL_DESC_DATETIME_INTERVAL_CODE,
                    date_code as SqlLen as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            get_small_int(h.ipd(), 1, SQL_DESC_DATETIME_INTERVAL_CODE),
            date_code
        );
        assert_eq!(
            stmt.inner.lock().unwrap().tvp_column_bindings[&1][0]
                .unwrap()
                .sql_datetime_interval_code,
            Some(date_code)
        );
    }

    #[test]
    fn focused_datetime_subtype_survives_until_datetime_type_is_set() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.vendor_attrs.store_param_focus(1);
            state.tvp_column_bindings.insert(
                1,
                vec![Some(crate::params::BoundParam {
                    input_output_type: SQL_PARAM_INPUT,
                    c_type: SQL_C_NUMERIC,
                    sql_type: SQL_NUMERIC,
                    column_size: 10,
                    decimal_digits: 2,
                    app_datetime_interval_code: None,
                    sql_datetime_interval_code: None,
                    app_precision: 10,
                    app_scale: 2,
                    parameter_value_ptr: ptr::null_mut(),
                    buffer_length: 0,
                    strlen_or_ind_ptr: ptr::null_mut(),
                    octet_length_ptr: ptr::null_mut(),
                })],
            );
        }

        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.apd(),
                    1,
                    SQL_DESC_DATETIME_INTERVAL_CODE,
                    SQL_CODE_TIMESTAMP as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                sql_set_desc_field_w(
                    h.apd(),
                    1,
                    SQL_DESC_TYPE,
                    SQL_DATETIME as isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );

        let state = stmt.inner.lock().unwrap();
        let binding = state.tvp_column_bindings[&1][0].as_ref().unwrap();
        assert_eq!(binding.c_type, crate::api::odbc_types::SQL_C_TYPE_TIMESTAMP);
        assert_eq!(
            binding.app_datetime_interval_code,
            Some(SqlSmallInt::try_from(SQL_CODE_TIMESTAMP).unwrap())
        );
        drop(state);
        let apd = unsafe { handle_from_raw::<DescHandle>(h.apd()) };
        assert!(apd.inner.lock().unwrap().records.is_empty());
    }

    #[test]
    fn focused_default_c_type_uses_the_declared_odbc_version() {
        for (odbc_version, expected_c_type) in [
            (
                crate::handles::OdbcVersion::Odbc3,
                crate::api::odbc_types::SQL_C_BINARY,
            ),
            (
                crate::handles::OdbcVersion::Odbc3_80,
                crate::api::odbc_types::SQL_C_SS_TIME2,
            ),
        ] {
            let h = TestHandles::with_env_dbc_stmt_version(odbc_version as u32);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let mut state = stmt.inner.lock().unwrap();
                state.vendor_attrs.store_param_focus(1);
                state.tvp_column_bindings.insert(
                    1,
                    vec![Some(crate::params::BoundParam {
                        input_output_type: SQL_PARAM_INPUT,
                        c_type: SQL_C_DEFAULT,
                        sql_type: crate::api::odbc_types::SQL_SS_TIME2,
                        column_size: 0,
                        decimal_digits: 0,
                        app_datetime_interval_code: None,
                        sql_datetime_interval_code: None,
                        app_precision: 0,
                        app_scale: 0,
                        parameter_value_ptr: ptr::null_mut(),
                        buffer_length: 0,
                        strlen_or_ind_ptr: ptr::null_mut(),
                        octet_length_ptr: ptr::null_mut(),
                    })],
                );
            }

            assert_eq!(
                unsafe {
                    sql_set_desc_field_w(
                        h.apd(),
                        1,
                        SQL_DESC_TYPE,
                        SQL_C_DEFAULT as isize as SqlPointer,
                        0,
                    )
                },
                SQL_SUCCESS
            );
            let state = stmt.inner.lock().unwrap();
            assert_eq!(
                state.tvp_column_bindings[&1][0].unwrap().c_type,
                expected_c_type
            );
        }
    }

    #[test]
    fn focused_tvp_array_size_uses_child_header_not_outer_apd() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);

        assert_eq!(
            unsafe {
                sql_set_desc_field_w(h.apd(), 1, SQL_DESC_ARRAY_SIZE, 2usize as SqlPointer, 0)
            },
            SQL_SUCCESS
        );
        assert_eq!(get_ulen(h.apd(), 2, SQL_DESC_ARRAY_SIZE), 2);

        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(0);
        assert_eq!(get_ulen(h.apd(), 0, SQL_DESC_ARRAY_SIZE), 1);
    }

    #[test]
    fn focused_tvp_count_uses_child_records_not_outer_apd() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);

        assert_eq!(
            unsafe { sql_set_desc_field_w(h.apd(), 3, SQL_DESC_COUNT, 2isize as SqlPointer, 0) },
            SQL_SUCCESS
        );
        assert_eq!(get_small_int(h.apd(), 2, SQL_DESC_COUNT), 2);
        assert!(
            unsafe { handle_from_raw::<DescHandle>(h.apd()) }
                .inner
                .lock()
                .unwrap()
                .records
                .is_empty()
        );

        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(0);
        assert_eq!(get_small_int(h.apd(), 0, SQL_DESC_COUNT), 0);
    }

    #[test]
    fn focused_apd_length_is_cleared_when_child_count_shrinks() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(1);

        assert_eq!(
            unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_LENGTH, 99isize as SqlPointer, 0) },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_set_desc_field_w(h.apd(), 0, SQL_DESC_COUNT, 0isize as SqlPointer, 0) },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { sql_set_desc_field_w(h.apd(), 0, SQL_DESC_COUNT, 1isize as SqlPointer, 0) },
            SQL_SUCCESS
        );

        assert_eq!(get_ulen(h.apd(), 1, SQL_DESC_LENGTH), 0);
    }

    #[test]
    fn set_desc_field_data_ptr_catches_precision_lowered_below_scale() {
        let h = TestHandles::with_env_dbc_stmt();
        unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_TYPE,
                SQL_C_NUMERIC as isize as SqlPointer,
                0,
            )
        };
        unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_PRECISION, 5isize as SqlPointer, 0) };
        unsafe { sql_set_desc_field_w(h.apd(), 1, SQL_DESC_SCALE, 5isize as SqlPointer, 0) };

        let ret = unsafe {
            sql_set_desc_field_w(h.apd(), 1, SQL_DESC_PRECISION, 4isize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);

        let mut numeric_buf = SqlNumericStruct::default();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_DATA_PTR,
                &mut numeric_buf as *mut SqlNumericStruct as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.apd()), ERR_INVALID_PRECISION_OR_SCALE);
    }

    #[test]
    fn set_desc_field_non_numeric_type_does_not_enforce_precision_bound() {
        let h = TestHandles::with_env_dbc_stmt();
        unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_TYPE,
                SQL_C_WCHAR as isize as SqlPointer,
                0,
            )
        };

        // Precision has no numeric-specific meaning for a character type; any
        // in-range SqlSmallInt is accepted.
        let ret = unsafe {
            sql_set_desc_field_w(h.apd(), 1, SQL_DESC_PRECISION, 100isize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
    }

    #[test]
    fn changing_type_to_numeric_replaces_stale_precision() {
        let h = TestHandles::with_env_dbc_stmt();
        // Precision 39 is out of range only once the type becomes SQL_C_NUMERIC.
        unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_TYPE,
                SQL_C_WCHAR as isize as SqlPointer,
                0,
            )
        };
        let ret = unsafe {
            sql_set_desc_field_w(h.apd(), 1, SQL_DESC_PRECISION, 39isize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        let ret = unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_TYPE,
                SQL_C_NUMERIC as isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);

        let mut numeric_buf = SqlNumericStruct::default();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.apd(),
                1,
                SQL_DESC_DATA_PTR,
                &mut numeric_buf as *mut SqlNumericStruct as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(
            get_small_int(h.apd(), 1, SQL_DESC_PRECISION),
            SQL_PREC_NUMERIC
        );
    }

    #[test]
    fn set_desc_field_name_write_and_read_back_on_ipd() {
        let h = TestHandles::with_env_dbc_stmt();
        // NUL-terminated: SQL_NTS tells read_utf16 to scan for the
        // terminator, so the buffer must actually have one.
        let name: Vec<u16> = "p1".encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_NAME,
                name.as_ptr() as SqlPointer,
                SQL_NTS.into(),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);

        let mut buf: [SqlWChar; 8] = [0; 8];
        let ret = unsafe {
            sql_get_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_NAME,
                buf.as_mut_ptr() as SqlPointer,
                SqlInteger::try_from(buf.len() * size_of::<SqlWChar>()).unwrap(),
                ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        let len = buf.iter().position(|c| *c == 0).unwrap();
        assert_eq!(String::from_utf16(&buf[..len]).unwrap(), "p1");
    }

    #[test]
    fn set_desc_field_parameter_type_accepts_valid_values_and_rejects_others() {
        let h = TestHandles::with_env_dbc_stmt();
        for valid in [SQL_PARAM_INPUT, SQL_PARAM_INPUT_OUTPUT, SQL_PARAM_OUTPUT] {
            let ret = unsafe {
                sql_set_desc_field_w(
                    h.ipd(),
                    1,
                    SQL_DESC_PARAMETER_TYPE,
                    valid as isize as SqlPointer,
                    0,
                )
            };
            assert_eq!(ret, SQL_SUCCESS, "valid parameter type {valid}");
        }

        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_PARAMETER_TYPE,
                9999isize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ipd()), ERR_INVALID_PARAMETER_TYPE);
    }

    #[test]
    fn set_desc_field_name_write_rejected_on_ard() {
        let h = TestHandles::with_env_dbc_stmt();
        let name: Vec<u16> = "x".encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ard(),
                1,
                SQL_DESC_NAME,
                name.as_ptr() as SqlPointer,
                SQL_NTS.into(),
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ard()), ERR_INVALID_DESCRIPTOR_FIELD);
    }

    /// Regression: a null `value_ptr` with `SQL_DESC_NAME` used to reach
    /// `read_utf16` unchecked and dereference null — reproduced as a
    /// non-unwinding process abort before the fix (`ffi_entry!`'s
    /// `catch_unwind` cannot intercept an abort). Must now fail cleanly.
    #[test]
    fn set_desc_field_name_null_value_ptr_returns_error_not_crash() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_NAME, ptr::null_mut(), SQL_NTS.into())
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ipd()), ERR_INVALID_NULL_POINTER);
    }

    /// Regression: `SQL_DESC_UNNAMED` is derived from `name` on read, but is
    /// writable on IPD to `SQL_UNNAMED` — the ODBC reference and msodbcsql's
    /// `SetIPDField` both make this the one legal write for the field,
    /// clearing the parameter name. Any other value (e.g. `SQL_NAMED`) is
    /// rejected with HY091.
    #[test]
    fn set_desc_field_unnamed_accepts_only_sql_unnamed() {
        let h = TestHandles::with_env_dbc_stmt();
        // NUL-terminated: SQL_NTS tells read_utf16 to scan for the
        // terminator, so the buffer must actually have one.
        let name: Vec<u16> = "p1".encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            sql_set_desc_field_w(
                h.ipd(),
                1,
                SQL_DESC_NAME,
                name.as_ptr() as SqlPointer,
                SQL_NTS.into(),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_UNNAMED), 0);

        let ret = unsafe {
            sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_UNNAMED, SQL_NAMED as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.ipd()), ERR_INVALID_DESCRIPTOR_FIELD);

        let ret = unsafe {
            sql_set_desc_field_w(h.ipd(), 1, SQL_DESC_UNNAMED, SQL_UNNAMED as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(get_small_int(h.ipd(), 1, SQL_DESC_UNNAMED), 1);
    }

    #[test]
    fn set_desc_field_array_size_zero_returns_error() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(h.apd(), 0, SQL_DESC_ARRAY_SIZE, 0isize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(&desc_diags(h.apd()), ERR_INVALID_ATTRIBUTE_VALUE);
    }

    #[test]
    fn set_desc_field_array_size_clamped_with_warning() {
        let h = TestHandles::with_env_dbc_stmt();
        let huge = (i32::MAX as isize) + 1000;
        let ret =
            unsafe { sql_set_desc_field_w(h.apd(), 0, SQL_DESC_ARRAY_SIZE, huge as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_last_diag(&desc_diags(h.apd()), WARN_ARRAY_SIZE_CHANGED);

        let mut array_size: SqlULen = 0;
        let ret = unsafe {
            sql_get_desc_field_w(
                h.apd(),
                0,
                SQL_DESC_ARRAY_SIZE,
                &mut array_size as *mut SqlULen as SqlPointer,
                0,
                ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(array_size, SqlULen::try_from(i32::MAX).unwrap());
    }

    #[test]
    fn set_desc_field_diagnostics_cleared_on_new_call() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe {
            sql_set_desc_field_w(h.ard(), 0, SQL_DESC_ALLOC_TYPE, 2isize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(desc_diags(h.ard()).len(), 1);

        // A subsequent successful call clears the stale diagnostic.
        let ret = unsafe {
            sql_set_desc_field_w(h.ard(), 0, SQL_DESC_ARRAY_SIZE, 5isize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert!(desc_diags(h.ard()).is_empty());
    }
}
