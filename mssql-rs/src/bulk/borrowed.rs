// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{BulkCopyColumnMetadata, ColumnData, SqlDbType};
use mssql_tds::core::TdsResult;
use mssql_tds::message::bulk_load::{
    BinaryPlpSource, StreamingBulkLoadWriter, TextEncoding, TextPlpSource, XmlPlpSource,
};

pub(crate) enum BorrowedCell<'a> {
    Binary(&'a [u8]),
    Text(&'a str),
    Xml(&'a str),
}

impl<'a> BorrowedCell<'a> {
    pub(crate) fn from_token(value: &'a ColumnData<'_>) -> Option<Self> {
        match value {
            ColumnData::Binary(Some(value)) => Some(Self::Binary(value)),
            ColumnData::String(Some(value)) => Some(Self::Text(value)),
            ColumnData::Xml(Some(value)) => Some(Self::Xml(value)),
            _ => None,
        }
    }

    fn eligible(&self, column: &BulkCopyColumnMetadata) -> bool {
        // Keep small materialized cells out of the fixed-size staging buffers.
        let length = match self {
            Self::Binary(bytes) => bytes.len(),
            Self::Text(text) | Self::Xml(text) => text.len(),
        };
        if length <= 64 * 1024 {
            return false;
        }
        !column.is_encrypted
            && column.length_type.is_plp()
            && matches!(
                (self, column.sql_type, column.tds_type),
                (Self::Binary(_), SqlDbType::VarBinary, 0xA5)
                    | (Self::Text(_), SqlDbType::VarChar, 0xA7)
                    | (Self::Text(_), SqlDbType::NVarChar, 0xE7)
                    | (Self::Xml(_), SqlDbType::Xml, 0xE7)
            )
    }

    // False selects the existing ready-value conversion, not a streaming fallback.
    // In particular, String -> XML must retain its existing no-added-BOM behavior.
    pub(crate) async fn try_write(
        self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        index: usize,
    ) -> TdsResult<bool> {
        if !writer
            .column_metadata(index)
            .is_some_and(|column| self.eligible(column))
        {
            return Ok(false);
        }
        // Observational capability preflight also checks private encryption
        // metadata. A declined descriptor retains ready compatibility; errors
        // after starting a streamed write are always propagated, never retried.
        let preflight = match self {
            Self::Binary(_) => writer.validate_binary_column(index, None),
            Self::Text(_) => writer.validate_text_column(index, None),
            Self::Xml(_) => writer.validate_xml_column(index, None),
        };
        if preflight.is_err() {
            return Ok(false);
        }
        match self {
            Self::Binary(bytes) => {
                writer
                    .write_binary_column(
                        index,
                        BinaryPlpSource::known_length(bytes, bytes.len() as u64),
                    )
                    .await?;
            }
            Self::Text(text) => {
                writer
                    .write_text_column(
                        index,
                        TextPlpSource::unknown_length(text.as_bytes(), TextEncoding::Utf8),
                    )
                    .await?;
            }
            Self::Xml(text) => {
                writer
                    .write_xml_column(
                        index,
                        XmlPlpSource::unknown_length(text.as_bytes(), TextEncoding::Utf8),
                    )
                    .await?;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
#[path = "borrowed_tests.rs"]
pub(crate) mod tests;
