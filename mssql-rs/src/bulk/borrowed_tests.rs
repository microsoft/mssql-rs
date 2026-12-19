// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::bulk::{BulkLoadRow, DecimalScaleReduction, TokenRow, write_adapter_value};
use async_trait::async_trait;
use mssql_tds::datatypes::bulk_copy_metadata::TypeLength;
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::test_bulk_support::{BulkWire, bulk_rows_wire};
use mssql_tds::token::tokens::SqlCollation;
use std::borrow::Cow;

pub(crate) struct ReadyRow(pub Vec<ColumnValues>, pub DecimalScaleReduction);

#[async_trait]
impl BulkLoadRow for ReadyRow {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        for value in &self.0 {
            let policy = match self.1 {
                DecimalScaleReduction::Exact => DecimalScaleReduction::Exact,
                #[cfg(feature = "arrow")]
                DecimalScaleReduction::RoundHalfAwayFromZero => {
                    DecimalScaleReduction::RoundHalfAwayFromZero
                }
            };
            write_adapter_value(writer, *column_index, value.clone(), policy).await?;
            *column_index += 1;
        }
        Ok(())
    }
}

pub(crate) fn column(kind: SqlDbType) -> BulkCopyColumnMetadata {
    let wire_type = match kind {
        SqlDbType::Xml | SqlDbType::Json => 0xE7,
        _ => kind.to_tds_type(),
    };
    BulkCopyColumnMetadata::new("v", kind, wire_type)
        .with_length(-1, TypeLength::Plp)
        .with_collation(SqlCollation {
            info: 0x0409,
            lcid_language_id: 0x0409,
            col_flags: 0,
            sort_id: 0,
        })
}

pub(crate) fn cell(wire: &BulkWire) -> &[u8] {
    assert_eq!(wire.payload.get(wire.metadata_len), Some(&0xD1));
    let end = wire.payload.len() - 9;
    assert_eq!(wire.payload.get(end), Some(&0xFD));
    wire.payload
        .get(wire.metadata_len + 1..end)
        .expect("row body")
}

pub(crate) fn plp(mut bytes: &[u8], bounded: bool) -> (bool, Vec<u8>) {
    let total = u64::from_le_bytes(bytes.get(..8).expect("PLP header").try_into().expect("u64"));
    bytes = bytes.get(8..).expect("PLP body");
    if total == u64::MAX {
        assert!(bytes.is_empty());
        return (true, Vec::new());
    }
    let mut data = Vec::new();
    loop {
        let n = u32::from_le_bytes(
            bytes
                .get(..4)
                .expect("chunk length")
                .try_into()
                .expect("u32"),
        ) as usize;
        bytes = bytes.get(4..).expect("chunk body");
        if n == 0 {
            break;
        }
        if bounded {
            assert!(n <= 64 * 1024);
        }
        data.extend_from_slice(bytes.get(..n).expect("complete chunk"));
        bytes = bytes.get(n..).expect("next chunk");
    }
    assert!(bytes.is_empty(), "exactly one terminator");
    if total != u64::MAX - 1 {
        assert_eq!(total, data.len() as u64);
    }
    (false, data)
}

#[tokio::test]
async fn token_borrowed_max_matches_ready_null_empty_and_unicode() {
    let large = format!("{}\u{1f600}\u{65e5}", "a".repeat(70_000));
    let below = "a".repeat(64 * 1024 - 1);
    let at = "a".repeat(64 * 1024);
    let above = "a".repeat(64 * 1024 + 1);
    for value in [
        None,
        Some(""),
        Some("a\u{e9}\u{1f600}"),
        Some(below.as_str()),
        Some(at.as_str()),
        Some(above.as_str()),
        Some(large.as_str()),
        Some("\u{feff}<x/>"),
    ] {
        for kind in [
            SqlDbType::VarBinary,
            SqlDbType::VarChar,
            SqlDbType::NVarChar,
            SqlDbType::Xml,
        ] {
            let mut row = TokenRow::new();
            row.push(match kind {
                SqlDbType::VarBinary => {
                    ColumnData::Binary(value.map(|s| Cow::Borrowed(s.as_bytes())))
                }
                SqlDbType::Xml => ColumnData::Xml(value.map(Cow::Borrowed)),
                _ => ColumnData::String(value.map(Cow::Borrowed)),
            });
            let ready = ReadyRow(
                row.iter()
                    .cloned()
                    .map(ColumnData::into_column_value)
                    .collect::<crate::Result<Vec<_>>>()
                    .expect("ready conversion"),
                DecimalScaleReduction::Exact,
            );
            let expected = bulk_rows_wire([ready], vec![column(kind)], None)
                .await
                .expect("ready write");
            let actual = bulk_rows_wire([row], vec![column(kind)], None)
                .await
                .expect("borrowed write");
            assert_eq!(
                actual.payload.get(..actual.metadata_len),
                expected.payload.get(..expected.metadata_len)
            );
            let streams = value.is_some_and(|text| text.len() > 64 * 1024);
            assert_eq!(plp(cell(&actual), streams), plp(cell(&expected), false));
            if !streams {
                assert_eq!(actual.payload, expected.payload);
            }
            assert_eq!(actual.conversion_loss, expected.conversion_loss);
        }
    }
}

#[test]
fn eligibility_requires_logical_type_wire_type_plp_and_no_encryption() {
    let large = "x".repeat(64 * 1024 + 1);
    let text = BorrowedCell::Text(&large);
    let binary = BorrowedCell::Binary(large.as_bytes());
    let xml = BorrowedCell::Xml(&large);
    for kind in [
        SqlDbType::Json,
        SqlDbType::Xml,
        SqlDbType::Udt,
        SqlDbType::Variant,
    ] {
        let mut metadata = column(kind);
        metadata.tds_type = 0xE7;
        assert!(!text.eligible(&metadata));
        metadata.tds_type = 0xA5;
        assert!(!binary.eligible(&metadata));
    }
    for (cell, kind) in [
        (text, SqlDbType::NVarChar),
        (binary, SqlDbType::VarBinary),
        (xml, SqlDbType::Xml),
    ] {
        assert!(cell.eligible(&column(kind)));
        let mut metadata = column(kind);
        metadata.is_encrypted = true;
        assert!(!cell.eligible(&metadata));
        metadata.is_encrypted = false;
        metadata.length_type = TypeLength::Variable(30);
        assert!(!cell.eligible(&metadata));
        metadata.length_type = TypeLength::Plp;
        metadata.tds_type = 0x26;
        assert!(!cell.eligible(&metadata));
    }
}

#[test]
fn materialized_text_streams_only_above_one_input_buffer() {
    for (text, streams) in [
        (String::new(), false),
        ("x".to_string(), false),
        ("a".repeat(64 * 1024 - 1), false),
        ("a".repeat(64 * 1024), false),
        ("a".repeat(64 * 1024 + 1), true),
        ("\u{1f600}".repeat(16 * 1024), false),
        (format!("{}x", "\u{1f600}".repeat(16 * 1024)), true),
    ] {
        for kind in [SqlDbType::VarChar, SqlDbType::NVarChar] {
            assert_eq!(BorrowedCell::Text(&text).eligible(&column(kind)), streams);
        }
        assert_eq!(
            BorrowedCell::Xml(&text).eligible(&column(SqlDbType::Xml)),
            streams
        );
    }
}

#[tokio::test]
async fn token_binary_ready_cutoff_preserves_payload() {
    for len in [0, 1, 64 * 1024 - 1, 64 * 1024, 64 * 1024 + 1] {
        let bytes = vec![0xA5; len];
        let streams = len > 64 * 1024;
        assert_eq!(
            BorrowedCell::Binary(&bytes).eligible(&column(SqlDbType::VarBinary)),
            streams
        );
        for value in [Cow::Borrowed(bytes.as_slice()), Cow::Owned(bytes.clone())] {
            let mut row = TokenRow::new();
            row.push(ColumnData::Binary(Some(value)));
            let actual = bulk_rows_wire([row], vec![column(SqlDbType::VarBinary)], None)
                .await
                .expect("binary write");
            assert_eq!(plp(cell(&actual), true), (false, bytes.clone()));
            let header = u64::from_le_bytes(
                cell(&actual)
                    .get(..8)
                    .expect("PLP header")
                    .try_into()
                    .expect("u64"),
            );
            assert_eq!(header, if streams { len as u64 } else { u64::MAX - 1 });
            if !streams {
                let ready = ReadyRow(
                    vec![ColumnValues::Bytes(bytes.clone())],
                    DecimalScaleReduction::Exact,
                );
                let expected = bulk_rows_wire([ready], vec![column(SqlDbType::VarBinary)], None)
                    .await
                    .expect("ready write");
                assert_eq!(actual.payload, expected.payload);
            }
        }
    }
}

#[test]
fn token_views_borrow_owned_and_borrowed_storage() {
    for data in [Cow::Borrowed("abc"), Cow::Owned("abc".to_string())] {
        let expected = data.as_ptr();
        let source = ColumnData::String(Some(data));
        assert!(
            matches!(BorrowedCell::from_token(&source), Some(BorrowedCell::Text(text)) if text.as_ptr() == expected)
        );
    }
    assert!(BorrowedCell::from_token(&ColumnData::String(None)).is_none());
    assert!(BorrowedCell::from_token(&ColumnData::Json(Some(Cow::Borrowed("{}")))).is_none());
}

#[tokio::test]
async fn token_ready_fallback_preserves_nonmax_and_string_to_xml_bom_policy() {
    for (metadata, value) in [
        (
            column(SqlDbType::Xml),
            ColumnData::String(Some(Cow::Borrowed("<x/>"))),
        ),
        (
            column(SqlDbType::Json),
            ColumnData::String(Some(Cow::Borrowed("{}"))),
        ),
        (
            column(SqlDbType::NVarChar).with_length(20, TypeLength::Variable(20)),
            ColumnData::String(Some(Cow::Borrowed("hello"))),
        ),
        (
            column(SqlDbType::VarBinary).with_length(20, TypeLength::Variable(20)),
            ColumnData::Binary(Some(Cow::Borrowed(b"hello"))),
        ),
    ] {
        let mut row = TokenRow::new();
        row.push(value.clone());
        let ready = ReadyRow(
            vec![value.into_column_value().expect("conversion")],
            DecimalScaleReduction::Exact,
        );
        let expected = bulk_rows_wire([ready], vec![metadata.clone()], None)
            .await
            .expect("ready");
        let actual = bulk_rows_wire([row], vec![metadata], None)
            .await
            .expect("fallback");
        assert_eq!(actual.payload, expected.payload);
    }
}

#[tokio::test]
async fn token_scalar_coercion_and_rejection_still_use_destination_metadata() {
    let mut row = TokenRow::new();
    row.push(ColumnData::I32(Some(42)));
    let big = BulkCopyColumnMetadata::new("n", SqlDbType::BigInt, 0x26)
        .with_length(8, TypeLength::Fixed(8));
    let actual = bulk_rows_wire([row], vec![big.clone()], None)
        .await
        .expect("widen");
    let expected = bulk_rows_wire(
        [ReadyRow(
            vec![ColumnValues::BigInt(42)],
            DecimalScaleReduction::Exact,
        )],
        vec![big],
        None,
    )
    .await
    .expect("ready");
    assert_eq!(actual.payload, expected.payload);
    let mut mismatch = TokenRow::new();
    mismatch.push(ColumnData::String(Some(Cow::Borrowed("not an integer"))));
    let int =
        BulkCopyColumnMetadata::new("n", SqlDbType::Int, 0x26).with_length(4, TypeLength::Fixed(4));
    assert!(bulk_rows_wire([mismatch], vec![int], None).await.is_err());
}
