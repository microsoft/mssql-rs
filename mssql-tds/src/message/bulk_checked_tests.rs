// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
#[path = "bulk_binary_tests.rs"]
mod bulk_binary_tests;
#[path = "bulk_text_tests.rs"]
mod bulk_text_tests;

use crate::connection::transport::network_transport::TransportSslHandler;
use crate::core::NegotiatedEncryptionSetting;
use crate::datatypes::bulk_copy_metadata::{SqlDbType, TypeLength};
use crate::io::packet_writer::tests::MockNetworkWriter;
use crate::io::reader_writer::NetworkWriter;
use crate::message::messages::PacketType;
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

fn int_columns(count: usize) -> Vec<BulkCopyColumnMetadata> {
    (0..count)
        .map(|i| {
            BulkCopyColumnMetadata::new(format!("c{i}"), SqlDbType::Int, 0x38)
                .with_length(4, TypeLength::Fixed(4))
                .with_nullable(false)
        })
        .collect()
}

struct Columns {
    ordinals: &'static [usize],
    reported: usize,
    swallow: bool,
}

#[async_trait]
impl BulkLoadRow for Columns {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        for &ordinal in self.ordinals {
            let result = writer
                .write_column_value(ordinal, &ColumnValues::Int(i32::try_from(ordinal).unwrap()))
                .await;
            if self.swallow {
                assert!(result.is_err());
            } else {
                result?;
            }
        }
        *column_index = self.reported;
        Ok(())
    }
}

async fn assert_rejected(row: &impl BulkLoadRow, written: usize, message: &str) {
    let mut net = MockNetworkWriter::new(512);
    let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
    let mut writer = StreamingBulkLoadWriter::new(
        &mut packet,
        "T".into(),
        int_columns(2),
        SqlCollation::default(),
    );
    writer.begin().await.unwrap();
    let before = writer.packet_writer.get_payload().into_inner().len();
    let error = writer.write_row_zerocopy(row).await.unwrap_err();
    assert!(error.to_string().contains(message), "{error}");
    let failed_payload = writer.packet_writer.get_payload().into_inner();
    assert_eq!(failed_payload.len(), before + 1 + written * 4);
    assert!(
        writer
            .write_column_value(0, &ColumnValues::Int(0))
            .await
            .is_err()
    );
    assert!(writer.write_raw_bytes(&[]).await.is_err());
    let _ = writer.packet_writer();
    assert!(writer.write_row_zerocopy(row).await.is_err());
    assert!(writer.finish().await.is_err());
    assert_eq!(
        writer.packet_writer.get_payload().into_inner(),
        failed_payload
    );
}

#[tokio::test]
async fn checked_ordinals_reject_skips_duplicates_and_extra_cells() {
    for (ordinals, written, message) in [
        (&[1][..], 0, "expected column 0, got 1"),
        (&[0, 0][..], 1, "expected column 1, got 0"),
        (&[0, 2][..], 1, "expected column 1, got 2"),
        (&[0, 1, 2][..], 2, "out of bounds"),
    ] {
        assert_rejected(
            &Columns {
                ordinals,
                reported: 2,
                swallow: false,
            },
            written,
            message,
        )
        .await;
    }
}

#[tokio::test]
async fn checked_width_does_not_trust_the_adapter_counter() {
    for ordinals in [&[][..], &[0][..]] {
        assert_rejected(
            &Columns {
                ordinals,
                reported: 2,
                swallow: false,
            },
            ordinals.len(),
            "checked columns but reported 2",
        )
        .await;
    }
    assert_rejected(
        &Columns {
            ordinals: &[0],
            reported: 1,
            swallow: false,
        },
        1,
        "expected 2 columns",
    )
    .await;
}

#[tokio::test]
async fn swallowed_cell_error_cannot_finalize_or_reset_via_raw_access() {
    assert_rejected(
        &Columns {
            ordinals: &[1],
            reported: 2,
            swallow: true,
        },
        0,
        "unfinished, failed, or completed",
    )
    .await;
}

struct SourceFailure;

#[async_trait]
impl BulkLoadRow for SourceFailure {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        _: &mut usize,
    ) -> TdsResult<()> {
        writer.write_column_value(0, &ColumnValues::Int(0)).await?;
        Err(Error::UsageError("original source failure".into()))
    }
}

#[tokio::test]
async fn source_error_is_preserved_and_poisoned() {
    assert_rejected(&SourceFailure, 1, "original source failure").await;
}

struct MixedRawRow;

#[async_trait]
impl BulkLoadRow for MixedRawRow {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        writer.write_column_value(0, &ColumnValues::Int(0)).await?;
        writer.write_raw_bytes(&1i32.to_le_bytes()).await?;
        writer.packet_writer().write_i32_async(2).await?;
        writer.write_column_value(3, &ColumnValues::Int(3)).await?;
        writer.write_column_value(4, &ColumnValues::Int(4)).await?;
        *column_index = 5;
        Ok(())
    }
}

async fn encode_twice(row: &impl BulkLoadRow) -> Vec<u8> {
    let mut net = MockNetworkWriter::new(512);
    {
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let mut writer = StreamingBulkLoadWriter::new(
            &mut packet,
            "T".into(),
            int_columns(5),
            SqlCollation::default(),
        );
        writer.begin().await.unwrap();
        writer.write_row_zerocopy(row).await.unwrap();
        writer.write_row_zerocopy(row).await.unwrap();
        assert_eq!(writer.finish().await.unwrap(), 2);
        assert!(writer.finish().await.is_err());
    }
    net.data
}

#[tokio::test]
async fn checked_and_legacy_mixed_raw_rows_have_identical_wire_bytes() {
    let checked = encode_twice(&Columns {
        ordinals: &[0, 1, 2, 3, 4],
        reported: 5,
        swallow: false,
    })
    .await;
    assert_eq!(checked, encode_twice(&MixedRawRow).await);
}

struct GatedWriter {
    inner: MockNetworkWriter,
    gate: Option<Arc<Notify>>,
    fail: bool,
}

#[async_trait]
impl TransportSslHandler for GatedWriter {
    async fn enable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
    async fn disable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
}

#[async_trait]
impl NetworkWriter for GatedWriter {
    async fn send(&mut self, data: &[u8]) -> TdsResult<()> {
        if let Some(gate) = self.gate.take() {
            gate.notified().await;
        }
        if self.fail {
            return Err(Error::UsageError("original network failure".into()));
        }
        self.inner.send(data).await
    }
    fn packet_size(&self) -> u32 {
        512
    }
    fn get_encryption_setting(&self) -> NegotiatedEncryptionSetting {
        NegotiatedEncryptionSetting::NoEncryption
    }
    fn note_reset_dispatched(&mut self) {}
    fn take_reset_dispatched(&mut self) -> bool {
        false
    }
}

#[derive(Default)]
struct FiveColumns {
    produced: AtomicUsize,
    released: AtomicUsize,
}

#[async_trait]
impl BulkLoadRow for FiveColumns {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        for ordinal in 0..5 {
            assert_eq!(self.released.load(Ordering::SeqCst), ordinal);
            self.produced.fetch_add(1, Ordering::SeqCst);
            let value =
                ColumnValues::Bytes(vec![ordinal as u8; if ordinal == 2 { 1024 } else { 1 }]);
            writer.write_column_value(*column_index, &value).await?;
            drop(value);
            self.released.fetch_add(1, Ordering::SeqCst);
            *column_index += 1;
        }
        Ok(())
    }
}

async fn gated_five_columns(drop_write: bool, fail_send: bool) {
    let gate = Arc::new(Notify::new());
    let mut net = GatedWriter {
        inner: MockNetworkWriter::new(512),
        gate: Some(Arc::clone(&gate)),
        fail: fail_send,
    };
    let row = FiveColumns::default();
    let metadata_len;
    {
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut net, None, None);
        let columns = (0..5)
            .map(|i| {
                BulkCopyColumnMetadata::new(format!("c{i}"), SqlDbType::VarBinary, 0xA5)
                    .with_length(1024, TypeLength::Variable(1024))
            })
            .collect();
        let mut writer =
            StreamingBulkLoadWriter::new(&mut packet, "T".into(), columns, SqlCollation::default());
        writer.begin().await.unwrap();
        metadata_len = writer.packet_writer.get_payload().into_inner().len() - 8;
        let mut write = Box::pin(writer.write_row_zerocopy(&row));
        assert!(futures::poll!(write.as_mut()).is_pending());
        assert_eq!(row.produced.load(Ordering::SeqCst), 3);
        assert_eq!(row.released.load(Ordering::SeqCst), 2);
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
            assert!(writer.write_row_zerocopy(&row).await.is_err());
            assert!(writer.finish().await.is_err());
            assert_eq!(row.produced.load(Ordering::SeqCst), 3);
            assert_eq!(row.released.load(Ordering::SeqCst), 2);
        } else {
            assert_eq!(writer.finish().await.unwrap(), 1);
            assert_eq!(row.produced.load(Ordering::SeqCst), 5);
            assert_eq!(row.released.load(Ordering::SeqCst), 5);
        }
    }
    if drop_write || fail_send {
        assert!(net.inner.data.is_empty());
        return;
    }
    let mut payload = Vec::new();
    let mut packets = net.inner.data.as_slice();
    while !packets.is_empty() {
        let length = usize::from(u16::from_be_bytes([packets[2], packets[3]]));
        payload.extend_from_slice(&packets[8..length]);
        packets = &packets[length..];
    }
    let mut expected = vec![TOKEN_ROW];
    for ordinal in 0u8..5 {
        let length = if ordinal == 2 { 1024u16 } else { 1u16 };
        expected.extend_from_slice(&length.to_le_bytes());
        expected.extend(std::iter::repeat_n(ordinal, usize::from(length)));
    }
    assert_eq!(
        &payload[metadata_len..metadata_len + expected.len()],
        expected
    );
    assert_eq!(payload[metadata_len + expected.len()], TOKEN_DONE);
}

#[tokio::test]
async fn five_columns_wait_for_packet_backpressure_before_producing_later_cells() {
    gated_five_columns(false, false).await;
}

#[tokio::test]
async fn dropped_cell_write_cannot_resume_or_finalize() {
    gated_five_columns(true, false).await;
}

#[tokio::test]
async fn network_cell_error_preserves_original_error_and_prevents_finalization() {
    gated_five_columns(false, true).await;
}
