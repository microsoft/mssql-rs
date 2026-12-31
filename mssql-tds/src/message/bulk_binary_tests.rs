// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::datatypes::tds_value_serializer::{PLP_NULL, PLP_UNKNOWN_LEN};
use bytes::Bytes;
use futures::stream;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::io::StreamReader;

const CHUNK: usize = 64 * 1024;

fn binary_column() -> BulkCopyColumnMetadata {
    BulkCopyColumnMetadata::new("b", SqlDbType::VarBinary, 0xA5).with_length(-1, TypeLength::Plp)
}

struct BinaryRow<R> {
    reader: R,
    length: Option<u64>,
}

impl<R: AsyncRead + Unpin> BulkLoadRowMut for BinaryRow<R> {
    fn column_count(&self) -> usize {
        1
    }

    fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        writer.validate_binary_column(0, self.length)
    }

    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        let source = match self.length {
            Some(length) => BinaryPlpSource::known_length(&mut self.reader, length),
            None => BinaryPlpSource::unknown_length(&mut self.reader),
        };
        writer.write_binary_column(0, source).await
    }
}

fn payload(mut packets: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    while !packets.is_empty() {
        let length = usize::from(u16::from_be_bytes([packets[2], packets[3]]));
        assert!((8..=512).contains(&length));
        result.extend_from_slice(&packets[8..length]);
        packets = &packets[length..];
    }
    result
}

async fn wire(row: &mut impl BulkLoadRowMut) -> Vec<u8> {
    let mut net = MockNetworkWriter::new(512);
    let metadata_len;
    {
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            vec![binary_column()],
            SqlCollation::default(),
        );
        writer.begin().await.unwrap();
        metadata_len = writer.packet_writer.get_payload().into_inner().len() - 8;
        writer.write_row_mut(row).await.unwrap();
        assert_eq!(writer.finish().await.unwrap(), 1);
    }
    let payload = payload(&net.data);
    assert_eq!(payload[metadata_len], TOKEN_ROW);
    // The client bulk DONE uses a four-byte row count.
    let done = payload.len() - 9;
    assert_eq!(payload[done], TOKEN_DONE);
    payload[metadata_len + 1..done].to_vec()
}

struct NullRow;

impl BulkLoadRowMut for NullRow {
    fn column_count(&self) -> usize {
        1
    }
    fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        writer.validate_binary_column(0, None)
    }
    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        writer.write_binary_column(0, BinaryPlpSource::null()).await
    }
}

#[tokio::test]
async fn binary_plp_null_empty_known_unknown_and_packet_splits() {
    assert_eq!(wire(&mut NullRow).await, PLP_NULL.to_le_bytes());
    for length in [0, 1, 503, CHUNK, CHUNK + 7] {
        for known in [false, true] {
            let mut row = BinaryRow {
                reader: io::Cursor::new(vec![0xAB; length]),
                length: known.then_some(length as u64),
            };
            let actual = wire(&mut row).await;
            let mut expected = if known {
                length as u64
            } else {
                PLP_UNKNOWN_LEN
            }
            .to_le_bytes()
            .to_vec();
            for chunk in vec![0xAB; length].chunks(CHUNK) {
                expected.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
                expected.extend_from_slice(chunk);
            }
            expected.extend_from_slice(&0u32.to_le_bytes());
            assert_eq!(actual, expected, "length={length}, known={known}");
            assert_eq!(row.reader.position(), length as u64);
        }
    }
}

#[tokio::test]
async fn pinned_owned_and_mutably_borrowed_readers_skip_empty_source_items() {
    for borrowed in [false, true] {
        // An unfold future is !Unpin. StreamReader adapts empty items to further
        // polling, rather than treating an intermediate empty item as EOF.
        let chunks = stream::unfold(0, |index| async move {
            match index {
                0 | 2 => Some((Ok::<_, io::Error>(Bytes::new()), index + 1)),
                1 | 3 => Some((Ok(Bytes::from_static(b"ab")), index + 1)),
                _ => None,
            }
        });
        let mut reader = Box::pin(StreamReader::new(chunks));
        let actual = if borrowed {
            wire(&mut BinaryRow {
                reader: reader.as_mut(),
                length: Some(4),
            })
            .await
        } else {
            wire(&mut BinaryRow {
                reader,
                length: Some(4),
            })
            .await
        };
        let mut expected = 4u64.to_le_bytes().to_vec();
        for _ in 0..2 {
            expected.extend_from_slice(&2u32.to_le_bytes());
            expected.extend_from_slice(b"ab");
        }
        expected.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(actual, expected);
    }
}

#[tokio::test]
async fn rejected_descriptors_and_width_fail_before_row_or_source_read() {
    let mut unsupported = vec![
        BulkCopyColumnMetadata::new("b", SqlDbType::VarBinary, 0xA5)
            .with_length(8000, TypeLength::Variable(8000)),
        BulkCopyColumnMetadata::new("b", SqlDbType::Binary, 0xAD)
            .with_length(16, TypeLength::Fixed(16)),
        BulkCopyColumnMetadata::new("t", SqlDbType::NVarChar, 0xE7)
            .with_length(-1, TypeLength::Plp),
        BulkCopyColumnMetadata::new("u", SqlDbType::Udt, 0xA5).with_length(-1, TypeLength::Plp),
    ];
    let mut encrypted = binary_column();
    encrypted.is_encrypted = true;
    unsupported.push(encrypted);
    for (columns, length, expected) in unsupported
        .into_iter()
        .map(|column| (vec![column], None, "Binary streaming"))
        .chain([
            (
                vec![binary_column()],
                Some(i32::MAX as u64 + 1),
                "SQL Server",
            ),
            (vec![binary_column()], Some(u64::MAX), "SQL Server"),
            (vec![binary_column(), binary_column()], None, "expected 2"),
        ])
    {
        let mut net = MockNetworkWriter::new(512);
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer =
            StreamingBulkLoadWriter::new(&mut packet, "T".into(), columns, SqlCollation::default());
        writer.set_allow_encrypted_value_modifications(true);
        writer.begin().await.unwrap();
        let before = writer.packet_writer.get_payload().into_inner();
        let mut row = BinaryRow {
            reader: io::Cursor::new(b"abc"),
            length,
        };
        let error = writer.write_row_mut(&mut row).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(row.reader.position(), 0);
        assert_eq!(writer.packet_writer.get_payload().into_inner(), before);
        assert!(writer.finish().await.is_err());
    }
}

struct Attempt<R> {
    reader: R,
    length: Option<u64>,
    ordinal: usize,
    swallow: bool,
}

impl<R: AsyncRead + Unpin> BulkLoadRowMut for Attempt<R> {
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
        let source = match self.length {
            Some(length) => BinaryPlpSource::known_length(&mut self.reader, length),
            None => BinaryPlpSource::unknown_length(&mut self.reader),
        };
        let result = writer.write_binary_column(self.ordinal, source).await;
        if self.swallow {
            assert!(result.is_err());
            assert!(matches!(writer.write_state, BulkWriteState::Failed));
            assert!(
                writer
                    .write_column_value(0, &ColumnValues::Null)
                    .await
                    .is_err()
            );
            assert!(
                writer
                    .write_binary_column(0, BinaryPlpSource::null())
                    .await
                    .is_err()
            );
            Ok(())
        } else {
            result
        }
    }
}

#[tokio::test]
async fn length_errors_do_not_terminate_or_advance_even_when_swallowed() {
    for (actual, declared, expected, written) in [
        (3, 2, "exceeds its declared", 0),
        (2, 3, "ended at 2", 2),
        (1, 0, "exceeds its declared", 0),
    ] {
        for swallow in [false, true] {
            let mut net = MockNetworkWriter::new(512);
            let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
            let mut writer = StreamingBulkLoadWriter::new(
                &mut packet,
                "T".into(),
                vec![binary_column()],
                SqlCollation::default(),
            );
            writer.begin().await.unwrap();
            let before = writer.packet_writer.get_payload().into_inner().len();
            let mut row = Attempt {
                reader: io::Cursor::new(vec![0xAB; actual]),
                length: Some(declared),
                ordinal: 0,
                swallow,
            };
            let error = writer.write_row_mut(&mut row).await.unwrap_err();
            assert!(
                error.to_string().contains(if swallow {
                    "unfinished, failed"
                } else {
                    expected
                }),
                "{error}"
            );
            let bytes = writer.packet_writer.get_payload().into_inner();
            let mut expected_bytes = vec![TOKEN_ROW];
            expected_bytes.extend_from_slice(&declared.to_le_bytes());
            if written != 0 {
                expected_bytes.extend_from_slice(&(written as u32).to_le_bytes());
                expected_bytes.extend(std::iter::repeat_n(0xAB, written));
            }
            assert_eq!(&bytes[before..], expected_bytes);
            assert_eq!(writer.rows_written, 0);
            assert!(writer.finish().await.is_err());
            assert_eq!(writer.packet_writer.get_payload().into_inner(), bytes);
        }
    }
}

#[tokio::test]
async fn dynamic_invalid_type_and_wrong_ordinal_reject_before_plp_header() {
    for (column, ordinal) in [(int_columns(1).remove(0), 0), (binary_column(), 1)] {
        let mut net = MockNetworkWriter::new(512);
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            vec![column],
            SqlCollation::default(),
        );
        writer.begin().await.unwrap();
        let before = writer.packet_writer.get_payload().into_inner().len();
        let mut row = Attempt {
            reader: io::Cursor::new(b"abc"),
            length: None,
            ordinal,
            swallow: true,
        };
        assert!(writer.write_row_mut(&mut row).await.is_err());
        assert_eq!(row.reader.position(), 0);
        assert_eq!(
            writer.packet_writer.get_payload().into_inner().len(),
            before + 1
        );
        assert!(writer.finish().await.is_err());
    }
}

struct GeneratedReader {
    remaining: usize,
    reads: Arc<AtomicUsize>,
    max_capacity: Arc<AtomicUsize>,
    fail: bool,
    pending: bool,
}

impl AsyncRead for GeneratedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.max_capacity
            .fetch_max(buf.remaining(), Ordering::SeqCst);
        if self.pending {
            return Poll::Pending;
        }
        if self.remaining == 0 {
            return Poll::Ready(if self.fail {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "original binary source failure",
                ))
            } else {
                Ok(())
            });
        }
        let count = self.remaining.min(buf.remaining());
        buf.initialize_unfilled_to(count).fill(0xAB);
        buf.advance(count);
        self.remaining -= count;
        Poll::Ready(Ok(()))
    }
}

struct FiveBinaryColumns<R> {
    reader: R,
    completed: Arc<AtomicUsize>,
}

impl<R: AsyncRead + Unpin> BulkLoadRowMut for FiveBinaryColumns<R> {
    fn column_count(&self) -> usize {
        5
    }
    fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
        writer.validate_binary_column(2, None)
    }
    async fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> TdsResult<()> {
        for ordinal in 0..5 {
            if ordinal == 2 {
                writer
                    .write_binary_column(ordinal, BinaryPlpSource::unknown_length(&mut self.reader))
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

async fn gated_binary(drop_write: bool, fail_send: bool) {
    let gate = Arc::new(Notify::new());
    let reads = Arc::new(AtomicUsize::new(0));
    let max_capacity = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let mut net = GatedWriter {
        inner: MockNetworkWriter::new(512),
        gate: Some(Arc::clone(&gate)),
        fail: fail_send,
    };
    let mut row = FiveBinaryColumns {
        reader: GeneratedReader {
            remaining: CHUNK * 3 + 1,
            reads: Arc::clone(&reads),
            max_capacity: Arc::clone(&max_capacity),
            fail: false,
            pending: false,
        },
        completed: Arc::clone(&completed),
    };
    let metadata_len;
    {
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut columns = int_columns(5);
        columns[2] = binary_column();
        let mut writer =
            StreamingBulkLoadWriter::new(&mut packet, "T".into(), columns, SqlCollation::default());
        writer.begin().await.unwrap();
        metadata_len = writer.packet_writer.get_payload().into_inner().len() - 8;
        let mut write = Box::pin(writer.write_row_mut(&mut row));
        assert!(futures::poll!(write.as_mut()).is_pending());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(completed.load(Ordering::SeqCst), 2);
        assert_eq!(max_capacity.load(Ordering::SeqCst), CHUNK);
        // Poll again while the network is gated: no producer prefetch.
        assert!(futures::poll!(write.as_mut()).is_pending());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        if drop_write {
            drop(write);
        } else {
            gate.notify_one();
            let result = write.await;
            if fail_send {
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
        if drop_write || fail_send {
            assert!(writer.write_row_mut(&mut row).await.is_err());
            assert!(writer.finish().await.is_err());
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            assert_eq!(completed.load(Ordering::SeqCst), 2);
        } else {
            assert_eq!(reads.load(Ordering::SeqCst), 5);
            assert_eq!(completed.load(Ordering::SeqCst), 5);
            assert_eq!(writer.finish().await.unwrap(), 1);
        }
    }
    if drop_write || fail_send {
        assert!(net.inner.data.is_empty());
    } else {
        let actual = payload(&net.inner.data);
        let mut expected = vec![TOKEN_ROW];
        expected.extend_from_slice(&0i32.to_le_bytes());
        expected.extend_from_slice(&1i32.to_le_bytes());
        expected.extend_from_slice(&PLP_UNKNOWN_LEN.to_le_bytes());
        for length in [CHUNK, CHUNK, CHUNK, 1] {
            expected.extend_from_slice(&(length as u32).to_le_bytes());
            expected.extend(std::iter::repeat_n(0xAB, length));
        }
        expected.extend_from_slice(&0u32.to_le_bytes());
        expected.extend_from_slice(&3i32.to_le_bytes());
        expected.extend_from_slice(&4i32.to_le_bytes());
        assert_eq!(
            &actual[metadata_len..metadata_len + expected.len()],
            expected
        );
        assert_eq!(actual[metadata_len + expected.len()], TOKEN_DONE);
    }
}

#[tokio::test]
async fn binary_backpressure_bounds_buffers_and_stops_later_columns() {
    gated_binary(false, false).await;
}

#[tokio::test]
async fn binary_dropped_network_write_latches_failure() {
    gated_binary(true, false).await;
}

#[tokio::test]
async fn binary_network_error_latches_failure() {
    gated_binary(false, true).await;
}

#[tokio::test]
async fn binary_source_error_is_preserved_and_pending_read_drop_is_terminal() {
    for pending in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut row = BinaryRow {
            reader: GeneratedReader {
                remaining: 2,
                reads: Arc::clone(&reads),
                max_capacity: Arc::new(AtomicUsize::new(0)),
                fail: true,
                pending,
            },
            length: None,
        };
        let mut net = MockNetworkWriter::new(512);
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            vec![binary_column()],
            SqlCollation::default(),
        );
        writer.begin().await.unwrap();
        let mut write = Box::pin(writer.write_row_mut(&mut row));
        if pending {
            assert!(futures::poll!(write.as_mut()).is_pending());
            drop(write);
        } else {
            let error = write.await.unwrap_err();
            let Error::Io(error) = error else {
                panic!("source error lost: {error}");
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "original binary source failure");
        }
        let bytes = writer.packet_writer.get_payload().into_inner();
        let polls = reads.load(Ordering::SeqCst);
        assert!(writer.write_row_mut(&mut row).await.is_err());
        assert!(writer.finish().await.is_err());
        assert_eq!(writer.packet_writer.get_payload().into_inner(), bytes);
        assert_eq!(reads.load(Ordering::SeqCst), polls);
    }
}
