// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{BulkWriteState, StreamingBulkLoadWriter};
use crate::core::TdsResult;
use crate::datatypes::bulk_copy_metadata::SqlDbType;
use crate::datatypes::sqldatatypes::TdsDataType;
use crate::datatypes::tds_value_serializer::{PLP_NULL, PLP_TERMINATOR, PLP_UNKNOWN_LEN};
use crate::error::Error;
use crate::io::packet_writer::TdsPacketWriter;
use std::future::Future;
use tokio::io::{AsyncRead, AsyncReadExt};

const BINARY_BUFFER_SIZE: usize = 64 * 1024;
const MAX_BINARY_BYTES: u64 = i32::MAX as u64;

/// A binary MAX value read into a driver-provided buffer, or SQL NULL.
///
/// Lengths are encoded wire bytes. Binary input is not transcoded. Use
/// [`Self::known_length`] when the exact length is known, otherwise use
/// [`Self::unknown_length`]. EOF terminates the value; a successful zero-byte
/// `AsyncRead` read means EOF, not an empty intermediate chunk. A temporarily
/// empty producer must return `Poll::Pending` and arrange to wake the reader.
///
/// The reader can be owned or mutably borrowed. For a non-`Unpin` reader, pass
/// `Pin<Box<R>>` or `Pin<&mut R>`; the reader itself is never moved. No `Send`
/// bound is imposed here. The returned write future is `Send` when its inputs
/// permit it.
///
/// The driver allocates at most one 64 KiB buffer for the current binary cell,
/// then writes directly through the existing bounded packet writer. It does
/// not retain returned chunks, create a producer task, or prefetch the next
/// chunk during a blocked packet write. Reader-owned storage (including a
/// small view retaining a large backing allocation) is caller-owned and is
/// **not** covered by this driver allocation bound. Packet buffers, metadata
/// and retained server diagnostics are separate memory categories.
pub struct BinaryPlpSource<R> {
    reader: Option<R>,
    encoded_length: Option<u64>,
}

impl<R> BinaryPlpSource<R> {
    /// Read exactly `encoded_length` bytes, then require EOF. Both too many and
    /// too few bytes are errors; no successful PLP terminator is written then.
    pub fn known_length(reader: R, encoded_length: u64) -> Self {
        Self {
            reader: Some(reader),
            encoded_length: Some(encoded_length),
        }
    }

    /// Read until EOF and emit the unknown-length PLP sentinel.
    pub fn unknown_length(reader: R) -> Self {
        Self {
            reader: Some(reader),
            encoded_length: None,
        }
    }
}

impl BinaryPlpSource<tokio::io::Empty> {
    /// SQL NULL: emits only the NULL sentinel, with no reader, chunk or terminator.
    pub fn null() -> Self {
        Self {
            reader: None,
            encoded_length: None,
        }
    }
}

/// A mutable, sequential row source for [`StreamingBulkLoadWriter::write_row_mut`].
///
/// This additive low-level interface leaves `BulkLoadRow` unchanged. It allows
/// an adapter to own and advance pinned readers without interior mutability.
/// No `Send`/`Sync` requirement or per-row boxed future is imposed. Async source
/// driving, operation cancellation and high-level bulk entry points are separate
/// from this low-level row adapter.
///
/// Implementations write each cell through the checked writer, await it, and
/// release its temporary storage before producing the next cell. Do not use
/// the legacy unvalidated raw-packet escape hatches.
///
/// ```no_run
/// use mssql_tds::core::TdsResult;
/// use mssql_tds::message::bulk_load::{
///     BinaryPlpSource, BulkLoadRowMut, StreamingBulkLoadWriter,
/// };
/// use std::pin::Pin;
/// use tokio::io::AsyncRead;
///
/// struct BinaryRow<R> { reader: Pin<Box<R>> }
/// impl<R: AsyncRead> BulkLoadRowMut for BinaryRow<R> {
///     fn column_count(&self) -> usize { 1 }
///     fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
///         writer.validate_binary_column(0, None)
///     }
///     async fn write_to_packet_mut(
///         &mut self, writer: &mut StreamingBulkLoadWriter<'_>,
///     ) -> TdsResult<()> {
///         writer.write_binary_column(
///             0, BinaryPlpSource::unknown_length(self.reader.as_mut()),
///         ).await
///     }
/// }
/// ```
pub trait BulkLoadRowMut {
    /// Number of destination cells, checked before ROW is emitted.
    fn column_count(&self) -> usize;

    /// Validate descriptors known before writing, without advancing sources.
    /// Call the writer's `validate_binary_column`, `validate_text_column` or
    /// `validate_xml_column` for each known stream. Dynamic descriptors are
    /// checked again by the cell writer.
    fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()>;

    /// Produce and write cells in destination ordinal order. Only successful
    /// cell writes advance the writer's ordinal; returning an error or dropping
    /// the row future prevents successful finalization.
    fn write_to_packet_mut(
        &mut self,
        writer: &mut StreamingBulkLoadWriter<'_>,
    ) -> impl Future<Output = TdsResult<()>>;
}

impl StreamingBulkLoadWriter<'_> {
    /// Preflight a binary stream descriptor without emitting bytes or polling
    /// its source. Only unencrypted VARBINARY(MAX) is supported, including when
    /// ciphertext passthrough is enabled. Fixed binary, non-PLP values, UDTs and
    /// nonbinary types are rejected; there is no materializing fallback.
    ///
    /// `encoded_length` is `None` for unknown length or NULL. Known lengths and
    /// streamed totals must not exceed SQL Server's 2^31 - 1 byte binary limit.
    /// A failed preflight is observational; an attempted row/cell write latches
    /// the failure. Mutable row adapters call this in their `validate` method
    /// so unsupported descriptors fail before ROW.
    pub fn validate_binary_column(
        &self,
        column_index: usize,
        encoded_length: Option<u64>,
    ) -> TdsResult<()> {
        let column = self.column_metadata.get(column_index).ok_or_else(|| {
            Error::UsageError(format!("Column index {column_index} out of bounds"))
        })?;
        if column.is_encrypted || column.encryption.is_some() {
            return Err(Error::UsageError(format!(
                "Binary streaming is not supported for encrypted column {column_index}"
            )));
        }
        if column.sql_type != SqlDbType::VarBinary
            || column.tds_type != TdsDataType::BigVarBinary as u8
            || !column.length_type.is_plp()
        {
            return Err(Error::UsageError(format!(
                "Binary streaming requires VARBINARY(MAX) at column {column_index}"
            )));
        }
        checked_binary_total(0, encoded_length.unwrap_or(0), None)?;
        Ok(())
    }

    /// Write one binary PLP cell using the same checked ordinal/failure state as
    /// [`Self::write_column_value`]. Call from a row adapter, not standalone.
    ///
    /// Reads are pull-based and each chunk is fully admitted to the packet
    /// writer before another read. A known-length source is probed for EOF;
    /// at most one byte beyond a declared or server limit is consumed. I/O
    /// errors retain their original `std::io::Error`. Any error or dropped
    /// future poisons the writer, including errors swallowed by a row adapter.
    pub async fn write_binary_column<R: AsyncRead + Unpin>(
        &mut self,
        column_index: usize,
        source: BinaryPlpSource<R>,
    ) -> TdsResult<()> {
        let previous = self.start_column(column_index)?;
        if !matches!(previous, BulkWriteState::Row { .. }) {
            return Err(Self::invalid_write_state());
        }
        self.validate_binary_column(column_index, source.encoded_length)?;
        let Some(mut reader) = source.reader else {
            self.packet_writer.write_u64_async(PLP_NULL).await?;
            self.complete_column(previous);
            return Ok(());
        };
        self.write_plp_stream(&mut reader, source.encoded_length, MAX_BINARY_BYTES)
            .await?;
        self.complete_column(previous);
        Ok(())
    }

    pub(super) async fn write_plp_stream<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        encoded_length: Option<u64>,
        maximum: u64,
    ) -> TdsResult<()> {
        self.packet_writer
            .write_u64_async(encoded_length.unwrap_or(PLP_UNKNOWN_LEN))
            .await?;

        let mut buffer = vec![0u8; BINARY_BUFFER_SIZE].into_boxed_slice();
        let mut total = 0u64;
        loop {
            let limit = encoded_length.unwrap_or(maximum);
            let capacity = (limit - total + 1).min(BINARY_BUFFER_SIZE as u64) as usize;
            let count = reader.read(&mut buffer[..capacity]).await?;
            if count == 0 {
                if encoded_length.is_some_and(|length| total != length) {
                    return Err(Error::UsageError(format!(
                        "PLP source ended at {total} bytes before its declared length"
                    )));
                }
                self.packet_writer.write_u32_async(PLP_TERMINATOR).await?;
                return Ok(());
            }
            total = checked_plp_total(total, count as u64, encoded_length, maximum)?;
            self.packet_writer.write_u32_async(count as u32).await?;
            self.packet_writer.write_async(&buffer[..count]).await?;
        }
    }

    /// Write a mutable row without changing the compatible `BulkLoadRow` trait.
    /// Width and known descriptors are validated before ROW; framing, checked
    /// cell state and completion use the existing writer. This does not create
    /// a second bulk operation or take ownership of connection recovery.
    pub async fn write_row_mut<R: BulkLoadRowMut>(&mut self, row: &mut R) -> TdsResult<()> {
        self.require_ready()?;
        self.write_state = BulkWriteState::Failed;
        let result = self.write_row_mut_inner(row).await;
        if result.is_err() {
            self.write_state = BulkWriteState::Failed;
        }
        result
    }

    async fn write_row_mut_inner<R: BulkLoadRowMut>(&mut self, row: &mut R) -> TdsResult<()> {
        let count = row.column_count();
        if count != self.column_metadata.len() {
            return Err(Error::UsageError(format!(
                "Bulk row has {count} columns, expected {} columns",
                self.column_metadata.len()
            )));
        }
        row.validate(self)?;
        self.start_row().await?;
        row.write_to_packet_mut(self).await?;
        self.complete_row(count)
    }
}

fn checked_binary_total(total: u64, count: u64, declared: Option<u64>) -> TdsResult<u64> {
    checked_plp_total(total, count, declared, MAX_BINARY_BYTES)
}

pub(super) fn checked_plp_total(
    total: u64,
    count: u64,
    declared: Option<u64>,
    maximum: u64,
) -> TdsResult<u64> {
    let total = total
        .checked_add(count)
        .ok_or_else(|| Error::UsageError("PLP byte count overflow".into()))?;
    if total > maximum {
        return Err(Error::UsageError(format!(
            "PLP exceeds SQL Server's {maximum} byte limit"
        )));
    }
    if declared.is_some_and(|length| total > length) {
        return Err(Error::UsageError(
            "PLP source exceeds its declared length".into(),
        ));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_totals_reject_overflow_and_server_limit_without_large_allocations() {
        assert!(
            checked_binary_total(u64::MAX, 1, None)
                .unwrap_err()
                .to_string()
                .contains("overflow")
        );
        assert!(
            checked_binary_total(MAX_BINARY_BYTES, 1, None)
                .unwrap_err()
                .to_string()
                .contains("SQL Server")
        );
        assert_eq!(
            checked_binary_total(MAX_BINARY_BYTES - 1, 1, None).unwrap(),
            MAX_BINARY_BYTES
        );
        assert!(checked_binary_total(1, 1, Some(1)).is_err());
    }
}
