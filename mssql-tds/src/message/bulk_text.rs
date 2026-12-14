// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::bulk_binary::checked_plp_total;
use super::{BulkWriteState, StreamingBulkLoadWriter};
use crate::core::TdsResult;
use crate::datatypes::bulk_copy_metadata::SqlDbType;
use crate::datatypes::sql_string::{ResolvedEncoding, encode_narrow_with, try_resolve_collation};
use crate::datatypes::tds_value_serializer::PLP_NULL;
use crate::error::Error;
use crate::io::packet_writer::TdsPacketWriter;
use encoding_rs::{Decoder, DecoderResult};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};

const INPUT_BYTES: usize = 64 * 1024;
const MAX_NARROW_BYTES: u64 = i32::MAX as u64;
const MAX_UNICODE_BYTES: u64 = MAX_NARROW_BYTES - 1;

/// Strict source encoding for streamed text and XML. BOMs do not override it.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum TextEncoding {
    /// UTF-8, including code points split across reads.
    Utf8,
    /// Little-endian UTF-16, including split bytes and surrogate pairs.
    Utf16Le,
}

/// A text MAX source consumed incrementally by the checked bulk writer.
///
/// The input encoding is explicit; NVARCHAR emits UTF-16LE and VARCHAR uses
/// the destination collation and the ready serializer's substitution policy.
/// Malformed source text is an error, never replacement text or successful EOF.
/// A source BOM is ordinary text (XML has separate BOM rules).
///
/// Lengths mean **encoded wire bytes**, not input bytes or characters. Prefer
/// [`Self::unknown_length`] when transcoding makes that length unknowable;
/// the driver never materializes the value to compute it. Known lengths are
/// checked for both overrun and underrun, including at the server size limit.
///
/// The reader may be owned or mutably borrowed. Pass `Pin<Box<R>>` or
/// `Pin<&mut R>` for a non-`Unpin` reader. No `Send` bound is imposed. As with
/// [`super::BinaryPlpSource`], zero bytes from `AsyncRead` means EOF; temporarily
/// empty producers must return `Pending`, not zero bytes.
///
/// Driver storage is a 64 KiB input buffer, the shared PLP writer's 64 KiB
/// output buffer, and fixed-size codec/carry state and small conversion scratch.
/// No input is polled during a blocked packet write. Reader-owned backing
/// allocations, packet buffers, metadata and retained diagnostics are separate
/// categories; this is not a measured allocation, RSS or throughput guarantee.
pub struct TextPlpSource<R> {
    reader: Option<R>,
    encoding: TextEncoding,
    encoded_length: Option<u64>,
}

impl<R> TextPlpSource<R> {
    /// Read strict text until EOF, without predicting the transcoded length.
    pub fn unknown_length(reader: R, encoding: TextEncoding) -> Self {
        Self {
            reader: Some(reader),
            encoding,
            encoded_length: None,
        }
    }

    /// Require exactly `encoded_length` destination wire bytes, then EOF.
    pub fn known_length(reader: R, encoding: TextEncoding, encoded_length: u64) -> Self {
        Self {
            reader: Some(reader),
            encoding,
            encoded_length: Some(encoded_length),
        }
    }
}

impl TextPlpSource<tokio::io::Empty> {
    /// SQL NULL, distinct from an empty non-NULL text value.
    pub fn null() -> Self {
        Self {
            reader: None,
            encoding: TextEncoding::Utf8,
            encoded_length: None,
        }
    }
}

/// An XML source with strict decoding and UTF-16LE wire output.
///
/// The writer inserts one leading UTF-16LE BOM, suppressing one leading input
/// U+FEFF even if its bytes span reads. Subsequent U+FEFFs remain payload.
/// Empty input emits BOM-only content, matching ready `SqlXml`; NULL emits
/// only the PLP NULL sentinel. A known length includes the BOM's two bytes.
/// XML syntax validation is the server's responsibility. This wrapper shares
/// [`TextPlpSource`]'s ownership, buffer, EOF and diagnostic limitations.
///
/// ```no_run
/// use mssql_tds::core::TdsResult;
/// use mssql_tds::message::bulk_load::{
///     BulkLoadRowMut, StreamingBulkLoadWriter, TextEncoding, XmlPlpSource,
/// };
/// use std::pin::Pin;
/// use tokio::io::AsyncRead;
/// struct XmlRow<R> { source: Pin<Box<R>> }
/// impl<R: AsyncRead> BulkLoadRowMut for XmlRow<R> {
///     fn column_count(&self) -> usize { 1 }
///     fn validate(&self, writer: &StreamingBulkLoadWriter<'_>) -> TdsResult<()> {
///         writer.validate_xml_column(0, None)
///     }
///     async fn write_to_packet_mut(&mut self, writer: &mut StreamingBulkLoadWriter<'_>)
///         -> TdsResult<()> {
///         writer.write_xml_column(0, XmlPlpSource::unknown_length(
///             self.source.as_mut(), TextEncoding::Utf8,
///         )).await
///     }
/// }
/// ```
pub struct XmlPlpSource<R>(TextPlpSource<R>);

impl<R> XmlPlpSource<R> {
    /// Stream XML without materializing or predicting the encoded length.
    pub fn unknown_length(reader: R, encoding: TextEncoding) -> Self {
        Self(TextPlpSource::unknown_length(reader, encoding))
    }

    /// Require `encoded_length` UTF-16LE bytes, including the leading BOM.
    pub fn known_length(reader: R, encoding: TextEncoding, encoded_length: u64) -> Self {
        Self(TextPlpSource::known_length(
            reader,
            encoding,
            encoded_length,
        ))
    }
}

impl XmlPlpSource<tokio::io::Empty> {
    /// SQL NULL, not BOM-only empty XML.
    pub fn null() -> Self {
        Self(TextPlpSource::null())
    }
}

impl StreamingBulkLoadWriter<'_> {
    /// Validate an unencrypted VARCHAR(MAX) or NVARCHAR(MAX) descriptor before
    /// ROW, without polling its reader. Other types have no collecting fallback.
    /// `None` denotes unknown length or NULL. Call in `BulkLoadRowMut::validate`;
    /// the cell method repeats validation and latches any failure.
    pub fn validate_text_column(
        &self,
        column_index: usize,
        encoded_length: Option<u64>,
    ) -> TdsResult<()> {
        self.validate_character_column(column_index, encoded_length, false)
    }

    /// Validate XML with NVARCHAR(MAX) bulk metadata (0xE7, never XMLTYPE 0xF1).
    /// Encrypted/specialized streams are rejected, even in passthrough mode.
    /// Non-NULL known lengths must be even and include at least the BOM.
    pub fn validate_xml_column(
        &self,
        column_index: usize,
        encoded_length: Option<u64>,
    ) -> TdsResult<()> {
        self.validate_character_column(column_index, encoded_length, true)
    }

    fn validate_character_column(
        &self,
        index: usize,
        length: Option<u64>,
        xml: bool,
    ) -> TdsResult<()> {
        let column = self
            .column_metadata
            .get(index)
            .ok_or_else(|| Error::UsageError(format!("Column index {index} out of bounds")))?;
        if column.is_encrypted || column.encryption.is_some() {
            return Err(Error::UsageError(format!(
                "Text/XML streaming is not supported for encrypted column {index}"
            )));
        }
        let valid = if xml {
            column.sql_type == SqlDbType::Xml && column.tds_type == 0xE7
        } else {
            matches!(
                (column.sql_type, column.tds_type),
                (SqlDbType::VarChar, 0xA7) | (SqlDbType::NVarChar, 0xE7)
            )
        };
        if !valid || !column.length_type.is_plp() {
            return Err(Error::UsageError(format!(
                "Text/XML streaming requires matching MAX bulk metadata at column {index}"
            )));
        }
        let unicode = column.tds_type == 0xE7;
        checked_plp_total(
            0,
            length.unwrap_or(0),
            None,
            if unicode {
                MAX_UNICODE_BYTES
            } else {
                MAX_NARROW_BYTES
            },
        )?;
        if length.is_some_and(|n| (unicode && n % 2 != 0) || (xml && n < 2)) {
            return Err(Error::UsageError(
                "UTF-16LE wire length must be even and XML must include its BOM".into(),
            ));
        }
        Ok(())
    }

    /// Write strict text through the same checked cell state and PLP pipeline
    /// as binary and ready values. Errors/dropped futures prevent finalization;
    /// only successful completion advances the ordinal and records conversion
    /// loss. Cooperative operation cancellation is not supplied by this helper.
    pub async fn write_text_column<R: AsyncRead + Unpin>(
        &mut self,
        column_index: usize,
        source: TextPlpSource<R>,
    ) -> TdsResult<()> {
        self.write_character_column(column_index, source, false)
            .await
    }

    /// Write XML through the common checked PLP writer, with one leading BOM.
    pub async fn write_xml_column<R: AsyncRead + Unpin>(
        &mut self,
        column_index: usize,
        source: XmlPlpSource<R>,
    ) -> TdsResult<()> {
        self.write_character_column(column_index, source.0, true)
            .await
    }

    async fn write_character_column<R: AsyncRead + Unpin>(
        &mut self,
        index: usize,
        source: TextPlpSource<R>,
        xml: bool,
    ) -> TdsResult<()> {
        let previous = self.start_column(index)?;
        if !matches!(previous, BulkWriteState::Row { .. }) {
            return Err(Self::invalid_write_state());
        }
        self.validate_character_column(index, source.encoded_length, xml)?;
        let Some(reader) = source.reader else {
            self.packet_writer.write_u64_async(PLP_NULL).await?;
            self.complete_column(previous);
            return Ok(());
        };
        let column = &self.column_metadata[index];
        let unicode = column.tds_type == 0xE7;
        let target = if unicode {
            Target::Unicode
        } else {
            // The ready serializer uses Latin-1 for absent/unmapped collations,
            // not the connection's fallback collation or Windows-1252.
            let resolved = column.collation.and_then(try_resolve_collation);
            if resolved.is_none() && column.collation.is_some() {
                tracing::warn!("Unsupported bulk column collation, falling back to Latin-1.");
            }
            Target::Narrow(resolved)
        };
        let mut reader = Transcoder::new(reader, source.encoding, target, xml);
        self.write_plp_stream(
            &mut reader,
            source.encoded_length,
            if unicode {
                MAX_UNICODE_BYTES
            } else {
                MAX_NARROW_BYTES
            },
        )
        .await?;
        if reader.had_loss {
            self.packet_writer.note_code_page_conversion_loss();
        }
        self.complete_column(previous);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Target {
    Unicode,
    Narrow(Option<ResolvedEncoding>),
}

struct Transcoder<R> {
    reader: R,
    decoder: Decoder,
    input: Box<[u8]>,
    start: usize,
    end: usize,
    eof: bool,
    finished: bool,
    target: Target,
    first_xml_text: bool,
    pending: [u8; 16],
    pending_start: usize,
    pending_end: usize,
    had_loss: bool,
}

impl<R> Transcoder<R> {
    fn new(reader: R, encoding: TextEncoding, target: Target, xml: bool) -> Self {
        let encoding = match encoding {
            TextEncoding::Utf8 => encoding_rs::UTF_8,
            TextEncoding::Utf16Le => encoding_rs::UTF_16LE,
        };
        let mut pending = [0; 16];
        if xml {
            pending[..2].copy_from_slice(&[0xFF, 0xFE]);
        }
        Self {
            reader,
            decoder: encoding.new_decoder_without_bom_handling(),
            input: vec![0; INPUT_BYTES].into_boxed_slice(),
            start: 0,
            end: 0,
            eof: false,
            finished: false,
            target,
            first_xml_text: xml,
            pending,
            pending_start: 0,
            pending_end: if xml { 2 } else { 0 },
            had_loss: false,
        }
    }

    fn encode(&mut self, text: &str) {
        let text = if self.first_xml_text && !text.is_empty() {
            self.first_xml_text = false;
            text.strip_prefix('\u{feff}').unwrap_or(text)
        } else {
            text
        };
        self.pending_start = 0;
        self.pending_end = 0;
        match self.target {
            Target::Unicode => {
                for unit in text.encode_utf16() {
                    self.pending[self.pending_end..self.pending_end + 2]
                        .copy_from_slice(&unit.to_le_bytes());
                    self.pending_end += 2;
                }
            }
            Target::Narrow(_) if text.is_ascii() => {
                // All supported narrow encodings preserve ASCII; avoid allocating
                // conversion scratch for each four-byte decoded chunk.
                self.pending[..text.len()].copy_from_slice(text.as_bytes());
                self.pending_end = text.len();
            }
            Target::Narrow(Some(encoding)) => {
                // Reuse the ready serializer's OEM/encoding_rs substitution
                // policy on at most four UTF-8 bytes, never on a whole value.
                let encoded = encode_narrow_with(text, encoding);
                self.had_loss |= encoded.had_loss;
                self.pending[..encoded.bytes.len()].copy_from_slice(&encoded.bytes);
                self.pending_end = encoded.bytes.len();
            }
            Target::Narrow(None) => {
                for c in text.chars() {
                    if let Ok(byte) = u8::try_from(u32::from(c)) {
                        self.pending[self.pending_end] = byte;
                        self.pending_end += 1;
                    } else {
                        self.had_loss = true;
                        for _ in 0..c.len_utf16() {
                            self.pending[self.pending_end] = b'?';
                            self.pending_end += 1;
                        }
                    }
                }
            }
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Transcoder<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let initial = output.filled().len();
        loop {
            let count = (this.pending_end - this.pending_start).min(output.remaining());
            output.put_slice(&this.pending[this.pending_start..this.pending_start + count]);
            this.pending_start += count;
            if output.remaining() == 0 || this.finished {
                return Poll::Ready(Ok(()));
            }
            if this.start == this.end && !this.eof {
                if output.filled().len() != initial {
                    return Poll::Ready(Ok(()));
                }
                let mut input = ReadBuf::new(&mut this.input);
                match Pin::new(&mut this.reader).poll_read(cx, &mut input) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) => {}
                }
                this.start = 0;
                this.end = input.filled().len();
                this.eof = this.end == 0;
            }
            let mut decoded = [0; 4];
            let (result, read, written) = this.decoder.decode_to_utf8_without_replacement(
                &this.input[this.start..this.end],
                &mut decoded,
                this.eof,
            );
            this.start += read;
            if matches!(result, DecoderResult::Malformed(..)) {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Malformed streamed UTF-8/UTF-16LE text",
                )));
            }
            this.finished = this.eof && result == DecoderResult::InputEmpty;
            let text = std::str::from_utf8(&decoded[..written])
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            this.encode(text);
        }
    }
}
