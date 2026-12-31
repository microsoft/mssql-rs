// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Populates the IRD (Implementation Row Descriptor) from result-set column
//! metadata after a successful execute or `SQLMoreResults` advance.
//!
//! AB#47437: before this, the IRD stayed permanently empty and
//! `SQLGetDescFieldW`/`SQLGetDescRecW` against it could never see a result
//! set's columns. Every field here is computed with the exact same mapping
//! functions `SQLDescribeColW` (`describe_col.rs`) and `SQLColAttributeW`
//! (`col_attribute.rs`) already use, so the IRD cannot disagree with either
//! of them for the same column.

use tracing::error;

use mssql_tds::connection::tds_client::TdsClient;
use mssql_tds::query::metadata::ColumnMetadata;

use crate::api::col_attribute::{desc_length, octet_length, precision};
use crate::api::describe_col::{decimal_digits, odbc_sql_type};
use crate::api::odbc_types::{SQL_NO_NULLS, SQL_NULLABLE, SqlSmallInt, SqlULen};
use crate::api::set_desc_field::datetime_interval_code_for;
use crate::api::sqlstate::{DiagMsg, ERR_FUNCTION_SEQUENCE};
use crate::handles::desc::{DataClassification, DescRecord};
use crate::handles::stmt::{STMT_STATE_EXEC_STARTED, STMT_STATE_PREPARED, StmtState};
use crate::handles::{DescHandle, StmtHandle, handle_from_raw};

/// Rewrites `stmt`'s IRD to describe `metadata`, growing or shrinking its
/// record count to match. Call after the STMT lock that advanced
/// `column_metadata` has already been dropped — this crate never holds a
/// STMT lock while acquiring a DESC lock (see bind_col.rs's rationale).
///
/// Wired into every place `column_metadata` advances to a new result set
/// (`finish_execute`, `SQLMoreResults`'s three advancing arms), including
/// with empty `metadata` for a no-column result, and into the end of a batch
/// through [`refresh_ended_batch_ird`]. `SQLCloseCursor` and
/// `SQLFreeStmt(SQL_CLOSE)` leave the IRD's data stale rather than emptied:
/// `get_desc_field.rs`/`set_desc_field.rs` answer every descriptor kind with
/// no awareness of the owning statement's cursor state, while
/// `SQLDescribeColW`/`SQLColAttributeW` refuse a closed cursor (AB#52131).
///
/// A poisoned IRD mutex fails the refresh (`Err`) rather than being logged
/// and ignored: now that the IRD is a real, first-class metadata source
/// (AB#47437), leaving it unrefreshed would let `SQLGetDescRecW`/
/// `SQLGetDescFieldW(IRD)` keep exposing the previous result set's records
/// while `SQLExecute`/`SQLMoreResults` still report success — an observable
/// inconsistency this driver did not have when the IRD was permanently
/// empty. The caller posts a diagnostic against the statement and fails the
/// call outright.
pub(super) fn populate_ird(
    stmt: &StmtHandle,
    metadata: &[ColumnMetadata],
    data_classification: Option<Box<[u8]>>,
) -> Result<(), ()> {
    let desc = unsafe { handle_from_raw::<DescHandle>(stmt.ird) };
    let Ok(mut desc_state) = desc.inner.lock() else {
        error!("populating IRD: mutex poisoned");
        return Err(());
    };
    desc_state.set_record_count(metadata.len(), desc.kind);
    for (i, meta) in metadata.iter().enumerate() {
        let record_number = SqlSmallInt::try_from(i + 1).unwrap_or(SqlSmallInt::MAX);
        if let Some(record) = desc_state.record_mut(record_number) {
            *record = ird_record_from_metadata(meta);
        }
    }
    desc_state.data_classification = data_classification.map(DataClassification::new);
    Ok(())
}

/// Rebuilds the IRD once `SQLMoreResults` ends the batch, from the description
/// the describe calls read (`StmtState::described_columns`): a prepared
/// statement's first row set, otherwise no records. msodbcsql's IRD
/// `SQL_DESC_COUNT` is 1 after `SQL_SUCCESS` then `SQL_NO_DATA` from a prepared
/// `SELECT 1 AS a; SELECT 1 AS a, 2 AS b, 3 AS c` (measured on 18.07.0001).
/// The copy is once per batch, outside the row path. Call without the STMT
/// lock held.
///
/// Gap: after a direct-execution batch ends, msodbcsql answers an IRD read with
/// `HY007`, as `SQLNumResultCols` and `SQLColAttribute` do here, while this
/// driver reports an empty IRD: `get_desc_field.rs` does not consult the owning
/// statement's state, which also leaves the IRD stale after `SQLCloseCursor`
/// (AB#52131).
pub(super) fn refresh_ended_batch_ird(stmt: &StmtHandle) -> Result<(), ()> {
    let columns = stmt
        .inner
        .lock()
        .map_err(|_| ())?
        .described_columns()
        .map(<[_]>::to_vec)
        .unwrap_or_default();
    populate_ird(stmt, &columns, None)
}
/// The diagnostic `SQLNumResultCols`, `SQLDescribeCol` and `SQLColAttribute`
/// post for a statement without an execution context. msodbcsql's IRD readers
/// report `unprepared` for a statement that is neither prepared nor on a result
/// (`GetIRDField`, which `SQLNumResultCols` and `SQLColAttributeW` call,
/// `sqlcdesc.cpp:6074-6084`; `GetIRDRec` and its `SQLDescribeColW` caller,
/// `sqlcdesc.cpp:7661-7665`, `5526-5531`), including after a close or idle
/// `SQLCancel` (measured directly on 18.6.2.1). Neither remaining case is
/// `HY010` in msodbcsql, but this driver does not implement them yet, so both
/// keep it:
/// - A prepared statement is answered from cached or server-described
///   metadata, or as a result without columns (AB#52131). `SQLNumResultCols`,
///   `SQLColAttribute` and `SQLDescribeCol` already answer after
///   `SQLMoreResults` ends the batch (`StmtState::described_columns`).
/// - A call made while another thread executes the statement waits on
///   `csStmt` and describes the new result (AB#52134). Driver Managers
///   serialize same-handle calls, so only a directly loaded driver sees this.
pub(super) fn missing_result_diag(stmt_state: &StmtState, unprepared: DiagMsg) -> DiagMsg {
    if stmt_state.has_state(STMT_STATE_PREPARED | STMT_STATE_EXEC_STARTED) {
        ERR_FUNCTION_SEQUENCE
    } else {
        unprepared
    }
}

/// Drops the IRD's `SQL_CA_SS_DATA_CLASSIFICATION` once its result set is gone:
/// when the request that runs a statement is sent, at batch end, and when a
/// statement that is not prepared closes its cursor. Matches where msodbcsql
/// clears it (`ClearColinfo`, `sqlcfunc.cpp:641`), measured on 18.07.0001: a
/// call that sends nothing, such as one refused as busy, keeps it. Call without
/// the STMT lock held. A poisoned IRD is left alone: `SQLGetDescField` already
/// fails on it.
pub(super) fn clear_ird_classification(stmt: &StmtHandle) {
    take_ird_classification(stmt);
}

/// Identifies the classification `stmt` reports now, for
/// [`clear_ird_classification_unless`]. Call without the STMT lock held.
pub(super) fn ird_classification_id(stmt: &StmtHandle) -> Option<u64> {
    let desc = unsafe { handle_from_raw::<DescHandle>(stmt.ird) };
    desc.inner
        .lock()
        .ok()
        .and_then(|desc_state| desc_state.data_classification.as_ref().map(|c| c.id))
}

/// [`clear_ird_classification`] unless `stmt` still reports a classification
/// `spared` names, rather than one a later execute replaced it with.
pub(super) fn clear_ird_classification_unless(stmt: &StmtHandle, spared: &[u64]) {
    let desc = unsafe { handle_from_raw::<DescHandle>(stmt.ird) };
    if let Ok(mut desc_state) = desc.inner.lock()
        && let Some(classification) = &desc_state.data_classification
        && !spared.contains(&classification.id)
    {
        desc_state.data_classification = None;
    }
}

fn take_ird_classification(stmt: &StmtHandle) -> Option<DataClassification> {
    let desc = unsafe { handle_from_raw::<DescHandle>(stmt.ird) };
    desc.inner
        .lock()
        .ok()
        .and_then(|mut desc_state| desc_state.data_classification.take())
}

/// The classification taken off the IRD just before the request that runs its
/// statement, held until that request is known to have been sent.
pub(super) struct PendingClassification {
    payload: Option<DataClassification>,
    requests_admitted: u64,
}

/// [`clear_ird_classification`] for the moment the request that runs `stmt`
/// is handed to `client`. Call without the STMT lock held.
pub(super) fn clear_for_send(stmt: &StmtHandle, client: &TdsClient) -> PendingClassification {
    PendingClassification {
        requests_admitted: client.requests_admitted(),
        payload: take_ird_classification(stmt),
    }
}

impl PendingClassification {
    /// Puts the classification back after a request that failed without
    /// reaching the server: mssql-tds rejected it while checking or recovering
    /// the connection, so it never admitted the request. msodbcsql likewise
    /// fails `GetBatchCtxOrRecover` before it reaches `ClearColinfo`
    /// (`sqlccmd.cpp:1870`, `sqlccmd.cpp:2893`).
    pub(super) fn restore_if_unsent(self, stmt: &StmtHandle, client: &TdsClient) {
        if client.requests_admitted() == self.requests_admitted {
            self.restore(stmt);
        }
    }

    /// Puts the classification back after a call that sent nothing.
    pub(super) fn restore(self, stmt: &StmtHandle) {
        let Some(payload) = self.payload else {
            return;
        };
        let desc = unsafe { handle_from_raw::<DescHandle>(stmt.ird) };
        if let Ok(mut desc_state) = desc.inner.lock()
            && desc_state.data_classification.is_none()
        {
            desc_state.data_classification = Some(payload);
        }
    }
}

fn ird_record_from_metadata(meta: &ColumnMetadata) -> DescRecord {
    let concise_type = odbc_sql_type(meta);
    DescRecord {
        concise_type,
        udt_names: None,
        udt_name_claimed: Default::default(),
        datetime_interval_code: datetime_interval_code_for(concise_type),
        length: SqlULen::try_from(desc_length(meta)).unwrap_or(0),
        octet_length: octet_length(meta),
        precision: precision(meta),
        scale: decimal_digits(meta),
        nullable: if meta.is_nullable() {
            SQL_NULLABLE
        } else {
            SQL_NO_NULLS
        },
        name: meta.column_name.clone(),
        parameter_type: 0,
        data_ptr: std::ptr::null_mut(),
        indicator_ptr: std::ptr::null_mut(),
        octet_length_ptr: std::ptr::null_mut(),
        data_bound: false,
        // IPD-only flag; meaningless on an IRD record.
        explicitly_bound: false,
        vector_dimension: crate::conversion::vector::metadata_dimensions(meta)
            .and_then(|dimensions| u16::try_from(dimensions).ok())
            .unwrap_or(0),
        case_sensitive: meta.is_case_sensitive(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{SQL_INTEGER, SqlHandle};
    use crate::test_support::TestHandles;
    use mssql_tds::test_client_support::int_columns;

    fn ird_records(h: &TestHandles) -> Vec<DescRecord> {
        let desc = unsafe { handle_from_raw::<DescHandle>(h.ird()) };
        desc.inner.lock().unwrap().records.clone()
    }

    /// Every field lands where `SQLDescribeColW`/`SQLColAttributeW` would
    /// report it for the same column, since they share these exact mapping
    /// functions.
    #[test]
    fn populate_ird_writes_records_consistent_with_describe_col() {
        let h = TestHandles::with_env_dbc_stmt();
        let metadata = int_columns(2);
        populate_ird(
            unsafe { handle_from_raw::<StmtHandle>(h.stmt) },
            &metadata,
            None,
        )
        .unwrap();

        let records = ird_records(&h);
        assert_eq!(records.len(), 2);
        for (i, record) in records.iter().enumerate() {
            assert_eq!(record.concise_type, SQL_INTEGER);
            assert_eq!(record.nullable, SQL_NULLABLE);
            assert_eq!(record.name, format!("c{}", i + 1));
            assert_eq!(record.datetime_interval_code, 0, "int is not a datetime");
        }
    }

    /// A later result set with fewer columns must shrink the IRD, not just
    /// overwrite the first N records and leave stale trailing ones behind.
    #[test]
    fn populate_ird_shrinks_to_a_narrower_later_result_set() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        populate_ird(stmt, &int_columns(3), None).unwrap();
        assert_eq!(ird_records(&h).len(), 3);

        populate_ird(stmt, &int_columns(1), None).unwrap();
        assert_eq!(ird_records(&h).len(), 1);
    }

    /// A no-column result (DDL/DML, or a statement-wise no-row result) must
    /// empty the IRD, not just leave a stale previous result set's columns
    /// behind.
    #[test]
    fn populate_ird_with_empty_metadata_empties_the_ird() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        populate_ird(stmt, &int_columns(2), None).unwrap();
        assert_eq!(ird_records(&h).len(), 2);

        populate_ird(stmt, &[], None).unwrap();
        assert!(ird_records(&h).is_empty());
    }

    #[test]
    fn json_metadata_agrees_across_column_and_descriptor_entrypoints() {
        use crate::api::exports::{SQLColAttributeW, SQLDescribeColW, SQLGetDescFieldW};
        use crate::api::odbc_types::*;
        use crate::handles::stmt::STMT_STATE_EXEC_CONTEXT;
        use mssql_tds::datatypes::sqldatatypes::{TdsDataType, TypeInfo};

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut metadata = int_columns(1);
        metadata[0].data_type = TdsDataType::Json;
        metadata[0].type_info = TypeInfo::partial_len(TdsDataType::Json, 0, None).unwrap();
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_CONTEXT);
            state.column_metadata = metadata.clone();
        }
        populate_ird(stmt, &metadata, None).unwrap();
        let (mut ty, mut size, mut scale) = (0, 99, -1);
        assert_eq!(
            unsafe {
                SQLDescribeColW(
                    h.stmt,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut ty,
                    &mut size,
                    &mut scale,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!((ty, size, scale), (SQL_SS_JSON, 0, 0));
        for (field, expected) in [
            (SQL_DESC_TYPE, SqlLen::from(SQL_SS_JSON)),
            (SQL_DESC_CONCISE_TYPE, SqlLen::from(SQL_SS_JSON)),
            (SQL_DESC_LENGTH, 0),
            (SQL_DESC_OCTET_LENGTH, 0),
            (SQL_DESC_DISPLAY_SIZE, 0),
            (SQL_DESC_PRECISION, 0),
            (SQL_DESC_SCALE, 0),
            (SQL_DESC_SEARCHABLE, 0),
            (SQL_DESC_CASE_SENSITIVE, 0),
        ] {
            let mut actual = -99;
            assert_eq!(
                unsafe {
                    SQLColAttributeW(
                        h.stmt,
                        1,
                        field,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut actual,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(actual, expected, "field {field}");
        }
        for (field, expected) in [
            (SQL_DESC_CONCISE_TYPE, SQL_SS_JSON),
            (SQL_DESC_TYPE, SQL_SS_JSON),
            (SQL_DESC_SEARCHABLE, 0),
        ] {
            let mut actual: SqlSmallInt = -99;
            let mut length: SqlInteger = -99;
            assert_eq!(
                unsafe {
                    SQLGetDescFieldW(
                        h.ird(),
                        1,
                        SqlSmallInt::try_from(field).unwrap(),
                        (&raw mut actual).cast(),
                        0,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(actual, expected);
            assert_eq!(length, 2, "field {field}");
        }
        let mut case_sensitive: SqlInteger = -99;
        let mut length: SqlInteger = -99;
        assert_eq!(
            unsafe {
                SQLGetDescFieldW(
                    h.ird(),
                    1,
                    SqlSmallInt::try_from(SQL_DESC_CASE_SENSITIVE).unwrap(),
                    (&raw mut case_sensitive).cast(),
                    0,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!((case_sensitive, length), (0, 4));
        let mut display_size: SqlLen = -99;
        length = -99;
        assert_eq!(
            unsafe {
                SQLGetDescFieldW(
                    h.ird(),
                    1,
                    SqlSmallInt::try_from(SQL_DESC_DISPLAY_SIZE).unwrap(),
                    (&raw mut display_size).cast(),
                    0,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(display_size, 0);
        assert_eq!(length, SqlInteger::try_from(size_of::<SqlLen>()).unwrap());
        for (field, expected) in [
            (SQL_DESC_TYPE_NAME, "json"),
            (SQL_DESC_LITERAL_PREFIX, "'"),
            (SQL_DESC_LITERAL_SUFFIX, "'"),
        ] {
            let mut text = [0u16; 16];
            let mut len = 0;
            assert_eq!(
                unsafe {
                    SQLGetDescFieldW(
                        h.ird(),
                        1,
                        SqlSmallInt::try_from(field).unwrap(),
                        text.as_mut_ptr().cast(),
                        32,
                        &mut len,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                String::from_utf16(&text[..usize::try_from(len).unwrap() / 2]).unwrap(),
                expected
            );
        }
        populate_ird(stmt, &int_columns(1), None).unwrap();
        assert_eq!(ird_records(&h)[0].concise_type, SQL_INTEGER);
    }

    #[test]
    fn case_sensitive_agrees_across_column_and_descriptor_entrypoints() {
        use crate::api::exports::{SQLColAttributeW, SQLGetDescFieldW};
        use crate::api::odbc_types::{SQL_DESC_CASE_SENSITIVE, SQL_SUCCESS, SqlInteger, SqlLen};
        use crate::handles::stmt::STMT_STATE_EXEC_CONTEXT;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut metadata = int_columns(2);
        metadata[0].flags |= 0x02;
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_CONTEXT);
            state.column_metadata = metadata.clone();
        }
        populate_ird(stmt, &metadata, None).unwrap();

        for (column, expected) in [(1, true), (2, false)] {
            let mut from_col_attribute: SqlLen = -99;
            assert_eq!(
                unsafe {
                    SQLColAttributeW(
                        h.stmt,
                        column,
                        SQL_DESC_CASE_SENSITIVE,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut from_col_attribute,
                    )
                },
                SQL_SUCCESS
            );
            let mut from_ird: SqlInteger = -99;
            let mut length: SqlInteger = -99;
            assert_eq!(
                unsafe {
                    SQLGetDescFieldW(
                        h.ird(),
                        SqlSmallInt::try_from(column).unwrap(),
                        SqlSmallInt::try_from(SQL_DESC_CASE_SENSITIVE).unwrap(),
                        (&raw mut from_ird).cast(),
                        0,
                        &mut length,
                    )
                },
                SQL_SUCCESS,
                "column {column}"
            );
            assert_eq!(
                from_col_attribute,
                SqlLen::from(expected),
                "column {column}"
            );
            assert_eq!(from_ird, SqlInteger::from(expected), "column {column}");
            assert_eq!(length, 4, "column {column}");
        }
    }

    /// Panics while holding the IRD lock, leaving the mutex poisoned.
    fn poison_ird(ird: SqlHandle) {
        let handle = unsafe { handle_from_raw::<DescHandle>(ird) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = handle.inner.lock().unwrap();
            panic!("poison the ird lock");
        }));
    }

    /// AB#47437: a poisoned IRD must fail the refresh outright (`Err`), not
    /// be silently logged and ignored — the caller relies on this to avoid
    /// reporting `SQL_SUCCESS` while `SQLGetDescRecW`/`SQLGetDescFieldW(IRD)`
    /// would keep exposing the previous result set's stale records.
    #[test]
    fn populate_ird_fails_on_a_poisoned_mutex() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        poison_ird(h.ird());
        assert!(populate_ird(stmt, &int_columns(1), None).is_err());
    }
}
