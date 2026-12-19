// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Server-free hooks for `benches/row_build.rs`; enabled by the `_bench` feature only.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use mssql_tds::datatypes::row_writer::RowWriter;
use mssql_tds::datatypes::sql_string::EncodingType;

use crate::column::{Column, ColumnType};
use crate::row::{DriverRowWriter, Row, RowSchema};

/// Builds rows through the production [`DriverRowWriter`] from borrowed wire bytes:
/// 3 NVARCHAR, 1 VARCHAR (UTF-8) and 4 INT columns.
pub struct RowBuilder {
    writer: DriverRowWriter,
    utf16: Vec<u8>,
    utf8: &'static [u8],
}

impl Default for RowBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl RowBuilder {
    pub fn new() -> Self {
        let columns: Vec<Column> = [
            ("a", ColumnType::NVarchar),
            ("b", ColumnType::NVarchar),
            ("c", ColumnType::NVarchar),
            ("d", ColumnType::Varchar),
            ("e", ColumnType::Int4),
            ("f", ColumnType::Int4),
            ("g", ColumnType::Int4),
            ("h", ColumnType::Int4),
        ]
        .into_iter()
        .map(|(name, ty)| Column::test_column(name, ty, 0))
        .collect();
        let name_map: HashMap<String, usize> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.clone(), i))
            .collect();
        Self {
            writer: DriverRowWriter::with_result_index(
                Arc::new(RowSchema { columns, name_map }),
                0,
            ),
            utf16: "row_name_123456789"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect(),
            utf8: b"row_name_123456789",
        }
    }

    pub fn build_row(&mut self, i: i32) -> Row {
        for col in 0..3 {
            self.writer
                .write_string(col, Cow::Borrowed(&self.utf16), EncodingType::Utf16);
        }
        self.writer
            .write_string(3, Cow::Borrowed(self.utf8), EncodingType::Utf8);
        for col in 4..8 {
            self.writer.write_i32(col, i);
        }
        self.writer.take_row()
    }
}
