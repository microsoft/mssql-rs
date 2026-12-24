// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Test-only bulk wire capture and send gating for downstream row adapters.

use crate::connection::bulk_copy::BulkLoadRow;
use crate::connection::transport::network_transport::TransportSslHandler;
use crate::core::{NegotiatedEncryptionSetting, TdsResult};
use crate::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata;
use crate::io::packet_writer::PacketWriter;
use crate::io::reader_writer::NetworkWriter;
use crate::message::bulk_load::StreamingBulkLoadWriter;
use crate::message::messages::PacketType;
use crate::token::tokens::SqlCollation;
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

/// Captured TDS message bodies, excluding packet headers.
pub struct BulkWire {
    /// COLMETADATA followed by ROWs and DONE.
    pub payload: Vec<u8>,
    /// Offset of the first ROW (or DONE for an empty iterator).
    pub metadata_len: usize,
    /// Whether a successful cell reported lossy narrow encoding.
    pub conversion_loss: bool,
}

/// Writes rows through the real checked writer without a live server.
///
/// When provided, `send_gate` consumes one permit per packet send. An empty
/// gate can deterministically pause a row while the test checks source demand.
/// This capture intentionally retains all output and is not a memory benchmark.
pub async fn bulk_rows_wire<R: BulkLoadRow>(
    rows: impl IntoIterator<Item = R>,
    columns: Vec<BulkCopyColumnMetadata>,
    send_gate: Option<Arc<Semaphore>>,
) -> TdsResult<BulkWire> {
    let sent_payload = Arc::new(AtomicUsize::new(0));
    let mut sink = BulkSink {
        sent: Vec::new(),
        send_gate,
        sent_payload: Arc::clone(&sent_payload),
    };
    let metadata_len;
    let conversion_loss;
    {
        let mut packet = PacketWriter::new(PacketType::BulkLoad, &mut sink, None, None);
        let mut writer =
            StreamingBulkLoadWriter::new(&mut packet, "T".into(), columns, SqlCollation::default());
        writer.begin().await?;
        metadata_len = sent_payload.load(Ordering::SeqCst)
            + writer.packet_writer().get_payload().position() as usize
            - 8;
        for row in rows {
            writer.write_row_zerocopy(&row).await?;
        }
        conversion_loss = writer.code_page_conversion_loss();
        writer.finish().await?;
    }
    let mut payload = Vec::new();
    let mut packets = sink.sent.as_slice();
    while !packets.is_empty() {
        let size = usize::from(u16::from_be_bytes([packets[2], packets[3]]));
        payload.extend_from_slice(&packets[8..size]);
        packets = &packets[size..];
    }
    Ok(BulkWire {
        payload,
        metadata_len,
        conversion_loss,
    })
}

struct BulkSink {
    sent: Vec<u8>,
    sent_payload: Arc<AtomicUsize>,
    send_gate: Option<Arc<Semaphore>>,
}

#[async_trait]
impl NetworkWriter for BulkSink {
    async fn send(&mut self, bytes: &[u8]) -> TdsResult<()> {
        if let Some(gate) = &self.send_gate {
            gate.acquire()
                .await
                .map_err(|error| crate::error::Error::UsageError(error.to_string()))?
                .forget();
        }
        self.sent_payload
            .fetch_add(bytes.len() - 8, Ordering::SeqCst);
        self.sent.extend_from_slice(bytes);
        Ok(())
    }
    fn packet_size(&self) -> u32 {
        4096
    }
    fn get_encryption_setting(&self) -> NegotiatedEncryptionSetting {
        NegotiatedEncryptionSetting::NoEncryption
    }
    fn note_reset_dispatched(&mut self) {}
    fn take_reset_dispatched(&mut self) -> bool {
        false
    }
}

#[async_trait]
impl TransportSslHandler for BulkSink {
    async fn enable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
    async fn disable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
}
