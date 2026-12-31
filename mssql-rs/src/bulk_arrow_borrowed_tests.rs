// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::bulk::borrowed::tests::{ReadyRow, cell, column, plp};
use arrow_array::Date64Array;
use arrow_schema::{Field, Schema};
use mssql_tds::datatypes::bulk_copy_metadata::{BulkCopyColumnMetadata, SqlDbType, TypeLength};
use mssql_tds::test_bulk_support::bulk_rows_wire;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

fn batch(arrays: Vec<Arc<dyn Array>>) -> RecordBatch {
    let fields: Vec<_> = arrays
        .iter()
        .enumerate()
        .map(|(i, a)| Field::new(format!("source{i}"), a.data_type().clone(), true))
        .collect();
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("batch")
}

#[tokio::test]
async fn arrow_borrowed_views_match_public_ready_conversion() {
    let long = format!("{}\u{1f600}\u{e9}", "a".repeat(70_000));
    let below = "a".repeat(64 * 1024 - 1);
    let at = "a".repeat(64 * 1024);
    let above = "a".repeat(64 * 1024 + 1);
    let text = vec![
        None,
        Some(""),
        Some("a\u{1f600}"),
        Some(below.as_str()),
        Some(at.as_str()),
        Some(above.as_str()),
        Some(long.as_str()),
    ];
    let bytes: Vec<_> = text.iter().map(|s| s.map(str::as_bytes)).collect();
    let mut arrays: Vec<(Arc<dyn Array>, SqlDbType)> = vec![
        (
            Arc::new(StringArray::from(text.clone())),
            SqlDbType::NVarChar,
        ),
        (
            Arc::new(LargeStringArray::from(text.clone())),
            SqlDbType::VarChar,
        ),
        (
            Arc::new(BinaryArray::from(bytes.clone())),
            SqlDbType::VarBinary,
        ),
        (
            Arc::new(LargeBinaryArray::from(bytes)),
            SqlDbType::VarBinary,
        ),
        (
            Arc::new(
                FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                    [None, Some(b"ab".as_slice()), Some(b"cd".as_slice())].into_iter(),
                    2,
                )
                .expect("fixed binary"),
            ),
            SqlDbType::VarBinary,
        ),
    ];
    for size in [1, 64 * 1024 - 1, 64 * 1024, 64 * 1024 + 1] {
        let bytes = vec![0xA5; size];
        let array = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
            [None, Some(bytes.as_slice())].into_iter(),
            size as i32,
        )
        .expect("fixed binary boundary");
        arrays.push((Arc::new(array), SqlDbType::VarBinary));
    }
    for (array, kind) in arrays {
        for index in 0..array.len() {
            let row = ArrowBulkRow {
                batch: Arc::new(batch(vec![Arc::clone(&array)])),
                row_idx: index,
            };
            let value =
                arrow_value_to_column_value(array.as_ref(), index).expect("public conversion");
            let expected = bulk_rows_wire(
                [ReadyRow(
                    vec![value],
                    DecimalScaleReduction::RoundHalfAwayFromZero,
                )],
                vec![column(kind)],
                None,
            )
            .await
            .expect("ready");
            let actual = bulk_rows_wire([row], vec![column(kind)], None)
                .await
                .expect("borrowed");
            assert_eq!(
                actual.payload.get(..actual.metadata_len),
                expected.payload.get(..expected.metadata_len)
            );
            let streams = arrow_borrowed_cell(array.as_ref(), index)
                .expect("cell")
                .is_some_and(|cell| match cell {
                    BorrowedCell::Binary(bytes) => bytes.len() > 64 * 1024,
                    BorrowedCell::Text(text) | BorrowedCell::Xml(text) => text.len() > 64 * 1024,
                });
            assert_eq!(plp(cell(&actual), streams), plp(cell(&expected), false));
            if !streams {
                assert_eq!(actual.payload, expected.payload);
            }
            assert_eq!(actual.conversion_loss, expected.conversion_loss);
        }
    }
}

#[test]
fn arrow_views_reference_array_storage_and_validate_indices() {
    let strings = StringArray::from(vec![Some("hello"), None]);
    assert!(
        matches!(arrow_borrowed_cell(&strings, 0).expect("cell"), Some(BorrowedCell::Text(text)) if text.as_ptr() == strings.value(0).as_ptr())
    );
    assert!(arrow_borrowed_cell(&strings, 1).expect("null").is_none());
    assert!(arrow_borrowed_cell(&strings, 2).is_err());
    let binary = BinaryArray::from(vec![b"abc".as_slice()]);
    assert!(
        matches!(arrow_borrowed_cell(&binary, 0).expect("cell"), Some(BorrowedCell::Binary(bytes)) if bytes.as_ptr() == binary.value(0).as_ptr())
    );
}

#[tokio::test]
async fn arrow_uses_destination_ordinals_and_preserves_scalar_rounding() {
    let values: Vec<Arc<dyn Array>> = vec![
        Arc::new(Int32Array::from(vec![42])),
        Arc::new(
            Decimal128Array::from(vec![-12345_i128])
                .with_precision_and_scale(10, 3)
                .expect("decimal"),
        ),
        Arc::new(StringArray::from(vec!["payload"])),
    ];
    let columns = vec![
        BulkCopyColumnMetadata::new("destination9", SqlDbType::BigInt, 0x26)
            .with_length(8, TypeLength::Fixed(8)),
        BulkCopyColumnMetadata::new("destination4", SqlDbType::Decimal, 0x6a)
            .with_precision_scale(8, 2),
        column(SqlDbType::NVarChar),
    ];
    let ready = ReadyRow(
        vec![
            ColumnValues::BigInt(42),
            ColumnValues::Decimal(DecimalParts::new(false, 8, 2, 1235)),
            ColumnValues::String(SqlString::from_utf8_string("payload".into())),
        ],
        DecimalScaleReduction::Exact,
    );
    let actual = bulk_rows_wire(arrow_rows([batch(values)]), columns.clone(), None)
        .await
        .expect("mixed row");
    let expected = bulk_rows_wire([ready], columns, None)
        .await
        .expect("normalized row");
    assert_eq!(actual.payload, expected.payload);
}

#[tokio::test]
async fn arrow_string_to_xml_and_nonmax_keep_ready_compatibility() {
    for metadata in [
        column(SqlDbType::Xml),
        column(SqlDbType::Json),
        column(SqlDbType::NVarChar).with_length(20, TypeLength::Variable(20)),
    ] {
        let array = StringArray::from(vec!["<x/>"]);
        let expected = bulk_rows_wire(
            [ReadyRow(
                vec![arrow_value_to_column_value(&array, 0).expect("value")],
                DecimalScaleReduction::Exact,
            )],
            vec![metadata.clone()],
            None,
        )
        .await
        .expect("ready");
        let actual = bulk_rows_wire(
            arrow_rows([batch(vec![Arc::new(array)])]),
            vec![metadata],
            None,
        )
        .await
        .expect("fallback");
        assert_eq!(actual.payload, expected.payload);
    }
}

#[tokio::test]
async fn blocked_sink_does_not_request_next_batch_and_releases_current_batch() {
    let demand = Arc::new(AtomicUsize::new(0));
    let array: Arc<dyn Array> = Arc::new(BinaryArray::from(vec![vec![7; 150_000].as_slice()]));
    let weak = Arc::downgrade(&array);
    let first = batch(vec![array]);
    let second = batch(vec![Arc::new(BinaryArray::from(vec![b"next".as_slice()]))]);
    let batches = [first, second].into_iter().inspect(|_| {
        demand.fetch_add(1, Ordering::SeqCst);
    });
    let gate = Arc::new(Semaphore::new(0));
    let future = bulk_rows_wire(
        arrow_rows(batches),
        vec![column(SqlDbType::VarBinary)],
        Some(Arc::clone(&gate)),
    );
    tokio::pin!(future);
    assert!(futures_util::poll!(&mut future).is_pending());
    assert_eq!(demand.load(Ordering::SeqCst), 1);
    assert!(
        weak.upgrade().is_some(),
        "current batch backing remains retained"
    );
    gate.add_permits(1000);
    future.await.expect("resume sends");
    assert_eq!(demand.load(Ordering::SeqCst), 2);
    assert!(weak.upgrade().is_none(), "completed batch backing released");
}

#[tokio::test]
async fn blocked_cell_is_awaited_before_later_conversion_and_drop_releases_batch() {
    let array: Arc<dyn Array> = Arc::new(BinaryArray::from(vec![vec![7; 150_000].as_slice()]));
    let weak = Arc::downgrade(&array);
    let invalid = Arc::new(Date64Array::from(vec![0]));
    let gate = Arc::new(Semaphore::new(0));
    let columns = vec![column(SqlDbType::VarBinary), column(SqlDbType::NVarChar)];
    {
        let future = bulk_rows_wire(
            arrow_rows([batch(vec![array, invalid])]),
            columns,
            Some(Arc::clone(&gate)),
        );
        tokio::pin!(future);
        assert!(
            futures_util::poll!(&mut future).is_pending(),
            "unsupported later cell must not be converted before send completes"
        );
        assert!(weak.upgrade().is_some());
    }
    assert!(
        weak.upgrade().is_none(),
        "dropping a blocked write releases retained batch"
    );
}
