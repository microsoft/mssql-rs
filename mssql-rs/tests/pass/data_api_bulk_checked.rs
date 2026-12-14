// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use async_trait::async_trait;
use mssql_rs::bulk::{BulkCopyOptions, BulkLoadRow};
use mssql_tds::core::TdsResult;
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::message::bulk_load::StreamingBulkLoadWriter;

struct CheckedRow;

#[async_trait]
impl BulkLoadRow for CheckedRow {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        for value in 1..=5 {
            writer
                .write_column_value(*column_index, &ColumnValues::Int(value))
                .await?;
            *column_index += 1;
        }
        Ok(())
    }
}

struct LegacyRawRow;

#[async_trait]
impl BulkLoadRow for LegacyRawRow {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        writer.write_raw_bytes(&1i32.to_le_bytes()).await?;
        writer.write_raw_bytes(&2i32.to_le_bytes()).await?;
        *column_index += 2;
        Ok(())
    }
}

fn accepts_row<R: BulkLoadRow>(_: R) {}

fn main() {
    accepts_row(CheckedRow);
    accepts_row(LegacyRawRow);
    let _ = BulkCopyOptions {
        batch_size: 0,
        timeout_sec: 30,
        check_constraints: false,
        fire_triggers: false,
        keep_identity: false,
        keep_nulls: false,
        table_lock: false,
        use_internal_transaction: false,
        notification_interval: 0,
        allow_encrypted_value_modifications: false,
    };
}
