// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Scripted bulk-writer support for downstream adapter unit tests.
//!
//! Available only with `test-util` (or in this crate's own tests). This capture
//! intentionally retains all emitted bytes; it is not a memory benchmark.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use tokio::sync::{Mutex, Semaphore};

use crate::core::TdsResult;
use crate::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata;
use crate::error::Error;
use crate::io::packet_writer::PacketWriter;
use crate::io::packet_writer::tds_packet_writer::PacketWriter as TdsPacketWriter;
use crate::io::packet_writer::{PacketWriter as PacketWriterTrait, TdsPacketType};
use crate::message::bulk_load::{BulkLoadRow, StreamingBulkLoadWriter};

/// Captured payload and the metadata prefix length for one checked bulk stream.
pub struct BulkWire {
    /// TDS packet payloads concatenated with transport headers removed.
    pub payload: Vec<u8>,
    /// Number of bytes before the first ROW token.
    pub metadata_len: usize,
    /// Whether a ready/streamed conversion reported character loss.
    pub conversion_loss: bool,
}

struct CaptureWriter {
    inner: PacketWriter,
    output: Arc<Mutex<Vec<u8>>>,
    payload_len: Arc<AtomicUsize>,
    send_gate: Option<Arc<Semaphore>>,
}

#[async_trait]
impl TdsPacketWriter for CaptureWriter {
    fn packet_writer(&mut self) -> &mut PacketWriter {
        &mut self.inner
    }

    fn packet_writer_ref(&self) -> &PacketWriter {
        &self.inner
    }

    async fn send_packet(&mut self, data: Bytes) -> TdsResult<()> {
        if let Some(gate) = &self.send_gate {
            gate.acquire()
                .await
                .map_err(|error| Error::ProtocolError(format!("test send gate closed: {error}")))?
                .forget();
        }
        let payload = data
            .get(8..)
            .ok_or_else(|| Error::ProtocolError("test packet missing TDS header".into()))?;
        self.output.lock().await.extend_from_slice(payload);
        self.payload_len.fetch_add(payload.len(), Ordering::SeqCst);
        Ok(())
    }
}

/// Write rows through the real checked writer and capture their packet payloads.
///
/// When provided, `send_gate` consumes one permit per packet send. A zero-permit
/// gate deterministically parks a write without timers or scheduler assumptions.
pub async fn bulk_rows_wire<R: BulkLoadRow>(
    rows: impl IntoIterator<Item = R>,
    columns: Vec<BulkCopyColumnMetadata>,
    send_gate: Option<Arc<Semaphore>>,
) -> TdsResult<BulkWire> {
    let output = Arc::new(Mutex::new(Vec::new()));
    let payload_len = Arc::new(AtomicUsize::new(0));
    let mut sink = CaptureWriter {
        inner: PacketWriter::new(
            4096,
            TdsPacketType::BulkLoad,
            BytesMut::new(),
            "phase7-adapter-test".into(),
        ),
        output: Arc::clone(&output),
        payload_len: Arc::clone(&payload_len),
        send_gate,
    };
    let mut writer = StreamingBulkLoadWriter::new(&mut sink, columns);
    writer.begin().await?;
    let buffered_metadata = writer.packet_writer().packet_writer_ref().packet.len() - 8;
    let metadata_len = payload_len.load(Ordering::SeqCst) + buffered_metadata;
    for row in rows {
        writer.write_row(&row).await?;
    }
    let conversion_loss = writer.has_conversion_loss();
    writer.finalize().await?;
    let payload = output.lock().await.clone();
    Ok(BulkWire {
        payload,
        metadata_len,
        conversion_loss,
    })
}
