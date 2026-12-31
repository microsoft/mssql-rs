// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::datatypes::column_values::SqlXml;
use crate::datatypes::sql_string::{EncodingType, SqlString};
use crate::datatypes::tds_value_serializer::{PLP_NULL, PLP_UNKNOWN_LEN};
use bytes::Bytes;
use futures::stream;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::io::StreamReader;

const CHUNK: usize = 64 * 1024;

#[tokio::test]
async fn multibyte_text_crosses_driver_input_and_output_boundaries() {
    for prefix in [CHUNK - 3, CHUNK - 2, CHUNK - 1, CHUNK, CHUNK + 1] {
        let text = format!("{}\u{1f600}\u{e9}\u{65e5}Z", "A".repeat(prefix));
        for encoding in [TextEncoding::Utf8, TextEncoding::Utf16Le] {
            for (kind, coll) in [
                (SqlDbType::NVarChar, None),
                (SqlDbType::Xml, None),
                (SqlDbType::VarChar, Some(collation(0x40, 0, 0x0409))),
                (SqlDbType::VarChar, Some(collation(0, 32, 0x0409))),
            ] {
                let xml = kind == SqlDbType::Xml;
                let value = if xml {
                    ColumnValues::Xml(SqlXml {
                        bytes: encoded(&text, TextEncoding::Utf16Le),
                    })
                } else {
                    ColumnValues::String(SqlString::new(
                        encoded(&text, TextEncoding::Utf16Le),
                        EncodingType::Utf16,
                    ))
                };
                let (_, ready, loss) = wire(&mut ReadyRow(value), column(kind, coll)).await;
                // Ready values may use value-sized chunks; parse without the streaming budget assertion.
                let n = u32::from_le_bytes(ready[8..12].try_into().unwrap()) as usize;
                let expected = &ready[12..12 + n];
                let (_, actual, actual_loss) = wire(
                    &mut TextRow {
                        reader: io::Cursor::new(encoded(&text, encoding)),
                        encoding,
                        length: Some(expected.len() as u64),
                        xml,
                    },
                    column(kind, coll),
                )
                .await;
                assert_eq!(plp(&actual).1, expected);
                assert_eq!(actual_loss, loss);
            }
        }
    }
}

struct SwallowedTextError {
    invalid_ordinal: bool,
}
impl BulkLoadRowMut for SwallowedTextError {
    fn column_count(&self) -> usize {
        1
    }
    fn validate(&self, _: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        Ok(())
    }
    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        let mut reader = io::Cursor::new(b"\xFF");
        assert!(
            writer
                .write_text_column(
                    usize::from(self.invalid_ordinal),
                    TextPlpSource::unknown_length(&mut reader, TextEncoding::Utf8)
                )
                .await
                .is_err()
        );
        if self.invalid_ordinal {
            assert_eq!(reader.position(), 0);
        }
        assert!(
            writer
                .write_binary_column(0, BinaryPlpSource::null())
                .await
                .is_err()
        );
        assert!(
            writer
                .write_xml_column(0, XmlPlpSource::null())
                .await
                .is_err()
        );
        assert!(
            writer
                .write_column_value(0, &ColumnValues::Null)
                .await
                .is_err()
        );
        Ok(())
    }
}

#[tokio::test]
async fn swallowed_text_error_and_invalid_ordinal_cannot_complete_row() {
    for invalid_ordinal in [true, false] {
        let mut net = MockNetworkWriter::new(512);
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            vec![column(SqlDbType::NVarChar, None)],
            SqlCollation::default(),
        );
        writer.begin().await.unwrap();
        assert!(
            writer
                .write_row_mut(&mut SwallowedTextError { invalid_ordinal })
                .await
                .is_err()
        );
        assert_eq!(writer.rows_written, 0);
        assert!(writer.finish().await.is_err());
    }
}

struct MixedRow;
impl BulkLoadRowMut for MixedRow {
    fn column_count(&self) -> usize {
        4
    }
    fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        writer.validate_binary_column(0, Some(1))?;
        writer.validate_text_column(1, Some(2))?;
        writer.validate_xml_column(2, Some(2))
    }
    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        writer
            .write_binary_column(0, BinaryPlpSource::known_length(io::Cursor::new(b"B"), 1))
            .await?;
        writer
            .write_text_column(
                1,
                TextPlpSource::known_length(io::Cursor::new(b"T"), TextEncoding::Utf8, 2),
            )
            .await?;
        writer
            .write_xml_column(
                2,
                XmlPlpSource::known_length(tokio::io::empty(), TextEncoding::Utf8, 2),
            )
            .await?;
        writer.write_column_value(3, &ColumnValues::Int(7)).await
    }
}

#[tokio::test]
async fn binary_text_xml_and_ready_values_share_ordinal_progression() {
    let mut net = MockNetworkWriter::new(512);
    {
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut columns = vec![
            column(SqlDbType::VarBinary, None),
            column(SqlDbType::NVarChar, None),
            column(SqlDbType::Xml, None),
        ];
        columns.extend(int_columns(1));
        let mut writer =
            StreamingBulkLoadWriter::new(&mut packet, "T".into(), columns, SqlCollation::default());
        writer.begin().await.unwrap();
        writer.write_row_mut(&mut MixedRow).await.unwrap();
        writer.write_row_mut(&mut MixedRow).await.unwrap();
        assert_eq!(writer.finish().await.unwrap(), 2);
    }
}

fn column(sql_type: SqlDbType, collation: Option<SqlCollation>) -> BulkCopyColumnMetadata {
    let mut column = BulkCopyColumnMetadata::new("v", sql_type, sql_type.to_bulk_copy_tds_type())
        .with_length(-1, TypeLength::Plp);
    column.collation = collation;
    column
}

fn collation(flags: u8, sort_id: u8, lcid: u32) -> SqlCollation {
    SqlCollation {
        info: lcid | (u32::from(flags) << 20),
        lcid_language_id: i32::try_from(lcid).unwrap(),
        col_flags: flags,
        sort_id,
    }
}

struct TextRow<R> {
    reader: R,
    encoding: TextEncoding,
    length: Option<u64>,
    xml: bool,
}

impl<R: AsyncRead + Unpin> BulkLoadRowMut for TextRow<R> {
    fn column_count(&self) -> usize {
        1
    }
    fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        if self.xml {
            writer.validate_xml_column(0, self.length)
        } else {
            writer.validate_text_column(0, self.length)
        }
    }
    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        if self.xml {
            let source = match self.length {
                Some(n) => XmlPlpSource::known_length(&mut self.reader, self.encoding, n),
                None => XmlPlpSource::unknown_length(&mut self.reader, self.encoding),
            };
            writer.write_xml_column(0, source).await
        } else {
            let source = match self.length {
                Some(n) => TextPlpSource::known_length(&mut self.reader, self.encoding, n),
                None => TextPlpSource::unknown_length(&mut self.reader, self.encoding),
            };
            writer.write_text_column(0, source).await
        }
    }
}

struct ReadyRow(ColumnValues);
impl BulkLoadRowMut for ReadyRow {
    fn column_count(&self) -> usize {
        1
    }
    fn validate(&self, _: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        Ok(())
    }
    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        writer.write_column_value(0, &self.0).await
    }
}

fn payload(mut packets: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    while !packets.is_empty() {
        let n = usize::from(u16::from_be_bytes([packets[2], packets[3]]));
        assert!((8..=512).contains(&n));
        result.extend_from_slice(&packets[8..n]);
        packets = &packets[n..];
    }
    result
}

async fn wire(
    row: &mut impl BulkLoadRowMut,
    column: BulkCopyColumnMetadata,
) -> (Vec<u8>, Vec<u8>, bool) {
    let mut net = MockNetworkWriter::new(512);
    let metadata_len;
    let loss;
    {
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            vec![column],
            collation(0, 0, 0x0409),
        );
        writer.begin().await.unwrap();
        metadata_len = writer.packet_writer.get_payload().into_inner().len() - 8;
        writer.write_row_mut(row).await.unwrap();
        loss = writer.code_page_conversion_loss();
        assert_eq!(writer.finish().await.unwrap(), 1);
    }
    let bytes = payload(&net.data);
    assert_eq!(bytes[metadata_len], TOKEN_ROW);
    assert_eq!(bytes[bytes.len() - 9], TOKEN_DONE);
    (
        bytes[..metadata_len].to_vec(),
        bytes[metadata_len + 1..bytes.len() - 9].to_vec(),
        loss,
    )
}

fn plp(bytes: &[u8]) -> (u64, Vec<u8>) {
    let header = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    if header == PLP_NULL {
        assert_eq!(bytes.len(), 8);
        return (header, Vec::new());
    }
    let mut offset = 8;
    let mut data = Vec::new();
    loop {
        let count = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        if count == 0 {
            break;
        }
        assert!(count <= CHUNK);
        data.extend_from_slice(&bytes[offset..offset + count]);
        offset += count;
    }
    assert_eq!(offset, bytes.len(), "exactly one PLP terminator");
    if header != PLP_UNKNOWN_LEN {
        assert_eq!(header, data.len() as u64);
    }
    (header, data)
}

fn encoded(text: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf16Le => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
    }
}

#[tokio::test]
async fn text_wire_parity_collations_and_every_input_boundary() {
    let text = "A\u{e9}\u{3b1}\u{65e5}\u{1f600}\u{feff}Z";
    for (kind, coll) in [
        (SqlDbType::NVarChar, None),
        (SqlDbType::VarChar, Some(collation(0x40, 0, 0x0409))),
        (SqlDbType::VarChar, Some(collation(0, 0, 0x0409))),
        (SqlDbType::VarChar, Some(collation(0, 32, 0x0409))),
        (SqlDbType::VarChar, Some(collation(0, 40, 0x0409))),
        (SqlDbType::VarChar, Some(collation(0, 0, 0x0411))),
        (SqlDbType::VarChar, Some(collation(0, 0, 0xFFFFF))),
        (SqlDbType::VarChar, None),
    ] {
        let value = ColumnValues::String(SqlString::new(
            encoded(text, TextEncoding::Utf16Le),
            EncodingType::Utf16,
        ));
        let (metadata, ready, loss) = wire(&mut ReadyRow(value), column(kind, coll)).await;
        let expected = plp(&ready).1;
        for encoding in [TextEncoding::Utf8, TextEncoding::Utf16Le] {
            let input = encoded(text, encoding);
            for split in 0..=input.len() {
                // Empty stream items are not AsyncRead EOF. The unfold source is !Unpin.
                for borrowed in [false, true] {
                    let parts = vec![
                        Bytes::copy_from_slice(&input[..split]),
                        Bytes::new(),
                        Bytes::copy_from_slice(&input[split..]),
                    ];
                    let chunks = stream::unfold(parts.into_iter(), |mut parts| async move {
                        parts.next().map(|bytes| (Ok::<_, io::Error>(bytes), parts))
                    });
                    let mut reader = Box::pin(StreamReader::new(chunks));
                    let length = (split % 2 == 0).then_some(expected.len() as u64);
                    let actual = if borrowed {
                        wire(
                            &mut TextRow {
                                reader: reader.as_mut(),
                                encoding,
                                length,
                                xml: false,
                            },
                            column(kind, coll),
                        )
                        .await
                    } else {
                        wire(
                            &mut TextRow {
                                reader,
                                encoding,
                                length,
                                xml: false,
                            },
                            column(kind, coll),
                        )
                        .await
                    };
                    assert_eq!(actual.0, metadata);
                    assert_eq!(
                        plp(&actual.1).1,
                        expected,
                        "split {split}, {encoding:?}, {coll:?}"
                    );
                    assert_eq!(actual.2, loss);
                    if coll.is_some_and(|collation| collation.utf8()) {
                        assert_eq!(actual.0[0], TOKEN_COLMETADATA);
                        assert_eq!(&actual.0[9..12], &[0xA7, 0xFF, 0xFF]);
                        // Raw LCID 0x0409 with fUTF8 at bit 26, then sort ID 0.
                        // Check emitted bytes independently of ready-value parity.
                        assert_eq!(&actual.0[12..17], &[0x09, 0x04, 0x00, 0x04, 0x00]);
                        assert_eq!(plp(&actual.1).1, text.as_bytes());
                        assert!(!actual.2, "UTF-8 must not report conversion loss");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn xml_bom_split_prefix_empty_and_bulk_metadata_match_ready() {
    for text in [
        "",
        "\u{feff}",
        "<r>\u{1f600}</r>",
        "\u{feff}<r/>",
        "\u{feff}\u{feff}<r/>",
    ] {
        let value = ColumnValues::Xml(SqlXml {
            bytes: encoded(text, TextEncoding::Utf16Le),
        });
        let (metadata, ready, _) = wire(&mut ReadyRow(value), column(SqlDbType::Xml, None)).await;
        assert_eq!(metadata[0], TOKEN_COLMETADATA);
        assert_eq!(metadata[9..12], [0xE7, 0xFF, 0xFF]);
        let expected = plp(&ready).1;
        assert_eq!(&expected[..2], &[0xFF, 0xFE]);
        if text.is_empty() {
            assert_eq!(expected.len(), 2);
        }
        for encoding in [TextEncoding::Utf8, TextEncoding::Utf16Le] {
            let input = encoded(text, encoding);
            for split in 0..=input.len() {
                let chunks = stream::iter([
                    Ok::<_, io::Error>(Bytes::copy_from_slice(&input[..split])),
                    Ok(Bytes::copy_from_slice(&input[split..])),
                ]);
                let (meta, actual, loss) = wire(
                    &mut TextRow {
                        reader: StreamReader::new(chunks),
                        encoding,
                        length: (split % 2 == 0).then_some(expected.len() as u64),
                        xml: true,
                    },
                    column(SqlDbType::Xml, None),
                )
                .await;
                assert_eq!(meta, metadata);
                assert_eq!(plp(&actual).1, expected);
                assert!(!loss);
            }
        }
    }
}

struct NullRow(bool);
impl BulkLoadRowMut for NullRow {
    fn column_count(&self) -> usize {
        1
    }
    fn validate(&self, _: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        Ok(())
    }
    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        if self.0 {
            writer.write_xml_column(0, XmlPlpSource::null()).await
        } else {
            writer.write_text_column(0, TextPlpSource::null()).await
        }
    }
}

#[tokio::test]
async fn text_xml_null_and_empty_remain_distinct() {
    for kind in [SqlDbType::NVarChar, SqlDbType::VarChar, SqlDbType::Xml] {
        let xml = kind == SqlDbType::Xml;
        let (_, null, _) = wire(&mut NullRow(xml), column(kind, None)).await;
        assert_eq!(plp(&null).0, PLP_NULL);
        for known in [false, true] {
            let (_, empty, _) = wire(
                &mut TextRow {
                    reader: tokio::io::empty(),
                    encoding: TextEncoding::Utf8,
                    length: known.then_some(if xml { 2 } else { 0 }),
                    xml,
                },
                column(kind, None),
            )
            .await;
            assert_eq!(plp(&empty).1, if xml { vec![0xFF, 0xFE] } else { vec![] });
        }
    }
}

#[tokio::test]
async fn malformed_final_and_middle_sequences_latch_failure_without_loss_note() {
    for (encoding, bytes) in [
        (TextEncoding::Utf8, &b"\xF0\x9F\x98"[..]),
        (TextEncoding::Utf8, &b"\xC0\xAF"[..]),
        (TextEncoding::Utf8, &b"\xED\xA0\x80"[..]),
        (TextEncoding::Utf8, &b"\xF4\x90\x80\x80"[..]),
        (TextEncoding::Utf8, &b"\x80Z"[..]),
        (TextEncoding::Utf16Le, &b"\x41"[..]),
        (TextEncoding::Utf16Le, &b"\x00\xD8"[..]),
        (TextEncoding::Utf16Le, &b"\x00\xDC"[..]),
        (TextEncoding::Utf16Le, &b"\x00\xD8A\x00"[..]),
    ] {
        for kind in [SqlDbType::VarChar, SqlDbType::NVarChar, SqlDbType::Xml] {
            let mut net = MockNetworkWriter::new(512);
            let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
            let mut writer = StreamingBulkLoadWriter::new(
                &mut packet,
                "T".into(),
                vec![column(kind, Some(collation(0, 0, 0x0409)))],
                SqlCollation::default(),
            );
            writer.begin().await.unwrap();
            let chunks = stream::iter(
                bytes
                    .iter()
                    .map(|b| Ok::<_, io::Error>(Bytes::copy_from_slice(&[*b]))),
            );
            let mut row = TextRow {
                reader: StreamReader::new(chunks),
                encoding,
                length: None,
                xml: kind == SqlDbType::Xml,
            };
            let Error::Io(error) = writer.write_row_mut(&mut row).await.unwrap_err() else {
                panic!("expected decoding error")
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(!writer.code_page_conversion_loss());
            let before = writer.packet_writer.get_payload().into_inner();
            assert!(
                writer
                    .write_column_value(0, &ColumnValues::Null)
                    .await
                    .is_err()
            );
            assert!(
                writer
                    .write_text_column(0, TextPlpSource::null())
                    .await
                    .is_err()
            );
            assert!(writer.finish().await.is_err());
            assert_eq!(writer.packet_writer.get_payload().into_inner(), before);
            assert_eq!(writer.rows_written, 0);
        }
    }
}

#[tokio::test]
async fn encoded_lengths_reject_expansion_underrun_and_xml_bom_overrun() {
    for (kind, text, length) in [
        (SqlDbType::NVarChar, "AB", 2),
        (SqlDbType::NVarChar, "A", 4),
        (SqlDbType::VarChar, "\u{1f600}", 1),
        (SqlDbType::VarChar, "\u{1f600}", 3),
        (SqlDbType::Xml, "A", 2),
        (SqlDbType::Xml, "", 4),
    ] {
        let mut net = MockNetworkWriter::new(512);
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            vec![column(kind, Some(collation(0, 0, 0x0409)))],
            SqlCollation::default(),
        );
        writer.begin().await.unwrap();
        let mut row = TextRow {
            reader: io::Cursor::new(text.as_bytes()),
            encoding: TextEncoding::Utf8,
            length: Some(length),
            xml: kind == SqlDbType::Xml,
        };
        assert!(writer.write_row_mut(&mut row).await.is_err());
        assert!(
            !writer.code_page_conversion_loss(),
            "failed lossy cells must not record successful conversion"
        );
        assert!(writer.finish().await.is_err());
    }
}

#[tokio::test]
async fn unsupported_streams_and_illegal_sizes_fail_preflight_without_reading() {
    let mut encrypted = column(SqlDbType::NVarChar, None);
    encrypted.is_encrypted = true;
    let fixed = BulkCopyColumnMetadata::new("v", SqlDbType::NVarChar, 0xE7)
        .with_length(20, TypeLength::Variable(20));
    for (col, xml, length) in [
        (encrypted, false, None),
        (fixed, false, None),
        (column(SqlDbType::Json, None), false, None),
        (column(SqlDbType::Xml, None), false, None),
        (column(SqlDbType::VarBinary, None), false, None),
        (column(SqlDbType::NVarChar, None), true, None),
        (column(SqlDbType::NVarChar, None), false, Some(1)),
        (
            column(SqlDbType::NVarChar, None),
            false,
            Some(i32::MAX as u64),
        ),
        (column(SqlDbType::VarChar, None), false, Some(u64::MAX)),
        (column(SqlDbType::Xml, None), true, Some(0)),
    ] {
        let mut net = MockNetworkWriter::new(512);
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            vec![col],
            SqlCollation::default(),
        );
        writer.set_allow_encrypted_value_modifications(true);
        writer.begin().await.unwrap();
        let before = writer.packet_writer.get_payload().into_inner();
        let mut row = TextRow {
            reader: io::Cursor::new(b"A"),
            encoding: TextEncoding::Utf8,
            length,
            xml,
        };
        assert!(writer.write_row_mut(&mut row).await.is_err());
        assert_eq!(row.reader.position(), 0);
        assert_eq!(writer.packet_writer.get_payload().into_inner(), before);
        assert!(writer.finish().await.is_err());
    }
    // XMLTYPE must not be accepted even though the logical type is XML.
    let mut xml = column(SqlDbType::Xml, None);
    xml.tds_type = 0xF1;
    let mut net = MockNetworkWriter::new(512);
    let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
    let writer =
        StreamingBulkLoadWriter::new(&mut packet, "T".into(), vec![xml], SqlCollation::default());
    assert!(writer.validate_xml_column(0, None).is_err());
}

#[test]
fn text_size_accounting_rejects_overflow_without_giant_allocations() {
    use crate::message::bulk_load::bulk_binary::checked_plp_total;
    let max = i32::MAX as u64 - 1;
    assert_eq!(checked_plp_total(max - 2, 2, None, max).unwrap(), max);
    assert!(checked_plp_total(max, 2, None, max).is_err());
    assert!(
        checked_plp_total(u64::MAX, 2, None, max)
            .unwrap_err()
            .to_string()
            .contains("overflow")
    );
    assert!(checked_plp_total(2, 2, Some(2), max).is_err());
}

struct GeneratedText {
    remaining: usize,
    reads: Arc<AtomicUsize>,
    capacity: Arc<AtomicUsize>,
    pending: bool,
    fail: bool,
}
impl AsyncRead for GeneratedText {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.capacity.fetch_max(buf.remaining(), Ordering::SeqCst);
        if self.pending {
            return Poll::Pending;
        }
        if self.remaining == 0 && self.fail {
            return Poll::Ready(Err(io::Error::other("original text source failure")));
        }
        let count = self.remaining.min(buf.remaining());
        buf.initialize_unfilled_to(count).fill(b'A');
        buf.advance(count);
        self.remaining -= count;
        Poll::Ready(Ok(()))
    }
}

struct FiveColumns {
    source: GeneratedText,
    completed: Arc<AtomicUsize>,
}
impl BulkLoadRowMut for FiveColumns {
    fn column_count(&self) -> usize {
        5
    }
    fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        writer.validate_text_column(2, None)
    }
    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        for ordinal in 0..5 {
            if ordinal == 2 {
                writer
                    .write_text_column(
                        ordinal,
                        TextPlpSource::unknown_length(&mut self.source, TextEncoding::Utf8),
                    )
                    .await?;
            } else {
                writer
                    .write_column_value(ordinal, &ColumnValues::Int(ordinal as i32))
                    .await?;
            }
            self.completed.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[tokio::test]
async fn text_backpressure_and_dropped_or_failed_network_writes() {
    for (drop_write, fail) in [(false, false), (true, false), (false, true)] {
        let gate = Arc::new(Notify::new());
        let reads = Arc::new(AtomicUsize::new(0));
        let capacity = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let mut row = FiveColumns {
            source: GeneratedText {
                remaining: CHUNK * 3 + 7,
                reads: Arc::clone(&reads),
                capacity: Arc::clone(&capacity),
                pending: false,
                fail: false,
            },
            completed: Arc::clone(&completed),
        };
        let mut net = GatedWriter {
            inner: MockNetworkWriter::new(512),
            gate: Some(Arc::clone(&gate)),
            fail,
        };
        let metadata_len;
        {
            let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
            let mut columns = int_columns(5);
            columns[2] = column(SqlDbType::NVarChar, None);
            let mut writer = StreamingBulkLoadWriter::new(
                &mut packet,
                "T".into(),
                columns,
                SqlCollation::default(),
            );
            writer.begin().await.unwrap();
            metadata_len = writer.packet_writer.get_payload().into_inner().len() - 8;
            let mut write = Box::pin(writer.write_row_mut(&mut row));
            assert!(futures::poll!(write.as_mut()).is_pending());
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            assert_eq!(capacity.load(Ordering::SeqCst), CHUNK);
            assert_eq!(completed.load(Ordering::SeqCst), 2);
            assert!(futures::poll!(write.as_mut()).is_pending());
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            if drop_write {
                drop(write);
            } else {
                gate.notify_one();
                let result = write.await;
                if fail {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("original network failure")
                    );
                } else {
                    result.unwrap();
                }
            }
            if drop_write || fail {
                assert!(writer.finish().await.is_err());
                assert_eq!(reads.load(Ordering::SeqCst), 1);
                assert_eq!(completed.load(Ordering::SeqCst), 2);
            } else {
                assert_eq!(writer.finish().await.unwrap(), 1);
                assert_eq!(completed.load(Ordering::SeqCst), 5);
            }
        }
        if !drop_write && !fail {
            let bytes = payload(&net.inner.data);
            let start = metadata_len + 1 + 8;
            let end = bytes.len() - 9 - 8;
            assert_eq!(
                plp(&bytes[start..end]).1,
                encoded(&"A".repeat(CHUNK * 3 + 7), TextEncoding::Utf16Le)
            );
            assert_eq!(&bytes[end..end + 4], &3i32.to_le_bytes());
            assert_eq!(&bytes[end + 4..end + 8], &4i32.to_le_bytes());
        }
    }
}

#[tokio::test]
async fn pending_source_drop_and_original_source_error_are_terminal() {
    for pending in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut row = TextRow {
            reader: GeneratedText {
                remaining: 1,
                reads: Arc::clone(&reads),
                capacity: Arc::new(AtomicUsize::new(0)),
                pending,
                fail: true,
            },
            encoding: TextEncoding::Utf8,
            length: None,
            xml: false,
        };
        let mut net = MockNetworkWriter::new(512);
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            vec![column(SqlDbType::NVarChar, None)],
            SqlCollation::default(),
        );
        writer.begin().await.unwrap();
        let mut write = Box::pin(writer.write_row_mut(&mut row));
        if pending {
            assert!(futures::poll!(write.as_mut()).is_pending());
            drop(write);
        } else {
            let Error::Io(error) = write.await.unwrap_err() else {
                panic!("source error lost")
            };
            assert_eq!(error.to_string(), "original text source failure");
        }
        let before = writer.packet_writer.get_payload().into_inner();
        let count = reads.load(Ordering::SeqCst);
        assert!(writer.write_row_mut(&mut row).await.is_err());
        assert!(writer.finish().await.is_err());
        assert_eq!(reads.load(Ordering::SeqCst), count);
        assert_eq!(writer.packet_writer.get_payload().into_inner(), before);
    }
}
