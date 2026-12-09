// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Connection-local encoding of application `SQL_C_CHAR` values, independent of
//! the server collation. Inputs are complete Unicode text chunks; this codec
//! does not retain streaming state or alter the process locale.

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::sync::OnceLock;

use mssql_tds::datatypes::sql_string::ResolvedEncoding;
use mssql_tds::encoding_rs;

use super::error::ConvError;
use crate::api::util::{DecodedUnit, StackDecoder};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClientEncoding(u32);

/// The single-byte code pages a SQL Server collation can select.
const SINGLE_BYTE_CODE_PAGES: [u32; 12] = [
    437, 850, 874, 1250, 1251, 1252, 1253, 1254, 1255, 1256, 1257, 1258,
];

/// The single-byte code page a column's `encoding` decodes.
fn single_byte_code_page(encoding: ResolvedEncoding) -> Option<u32> {
    let encoding = match encoding {
        ResolvedEncoding::Oem437 => return Some(437),
        ResolvedEncoding::Oem850 => return Some(850),
        ResolvedEncoding::EncodingRs(encoding) => encoding,
    };
    [
        (encoding_rs::WINDOWS_874, 874),
        (encoding_rs::WINDOWS_1250, 1250),
        (encoding_rs::WINDOWS_1251, 1251),
        (encoding_rs::WINDOWS_1252, 1252),
        (encoding_rs::WINDOWS_1253, 1253),
        (encoding_rs::WINDOWS_1254, 1254),
        (encoding_rs::WINDOWS_1255, 1255),
        (encoding_rs::WINDOWS_1256, 1256),
        (encoding_rs::WINDOWS_1257, 1257),
        (encoding_rs::WINDOWS_1258, 1258),
    ]
    .into_iter()
    .find_map(|(candidate, code_page)| (candidate == encoding).then_some(code_page))
}

#[cfg(any(test, feature = "e2e-test-client-code-page"))]
const E2E_TEST_CLIENT_CODE_PAGE: &str = "MSSQL_ODBC_TEST_CLIENT_CODE_PAGE";

#[derive(Debug)]
pub(crate) struct ClientEncoded<'a> {
    pub(crate) bytes: Cow<'a, [u8]>,
    pub(crate) had_loss: bool,
}

/// Text to encode for the client: in hand, or still in its wire encoding.
#[derive(Clone, Copy)]
pub(crate) enum ClientText<'a> {
    Str(&'a str),
    Encoded(&'a [u8], ResolvedEncoding),
}

impl<'a> ClientText<'a> {
    /// The text, decoded with malformed input replaced as
    /// `SqlString::decode` replaces it.
    pub(crate) fn decoded(self) -> Cow<'a, str> {
        match self {
            Self::Str(text) => Cow::Borrowed(text),
            Self::Encoded(bytes, encoding) => encoding.decode_without_bom_handling(bytes).0,
        }
    }

    /// Visits the characters of [`Self::decoded`] in order until `visit`
    /// breaks, decoding through a stack buffer instead of a `String`.
    pub(crate) fn try_for_each_char<B>(
        self,
        mut visit: impl FnMut(char) -> Result<ControlFlow<B>, ConvError>,
    ) -> Result<ControlFlow<B>, ConvError> {
        let mut visit_all = |text: &str| -> Result<ControlFlow<B>, ConvError> {
            for ch in text.chars() {
                if let ControlFlow::Break(value) = visit(ch)? {
                    return Ok(ControlFlow::Break(value));
                }
            }
            Ok(ControlFlow::Continue(()))
        };
        let (mut bytes, encoding) = match self {
            Self::Str(text) => return visit_all(text),
            Self::Encoded(bytes, encoding) => (bytes, encoding),
        };
        let mut decoder = StackDecoder::new(encoding).ok_or(ConvError::Internal)?;
        let mut decoded = [0_u8; 256];
        loop {
            let (result, read, written, _) =
                <u8 as DecodedUnit>::decode_last(&mut decoder, bytes, &mut decoded);
            bytes = &bytes[read..];
            // The decoder writes whole characters only.
            let text = std::str::from_utf8(&decoded[..written]).map_err(|_| ConvError::Internal)?;
            if let ControlFlow::Break(value) = visit_all(text)? {
                return Ok(ControlFlow::Break(value));
            }
            if result == encoding_rs::CoderResult::InputEmpty {
                return Ok(ControlFlow::Continue(()));
            }
        }
    }
}

/// UTF-16 units [`ClientEncoding::encode_chunks`] converts per call.
#[cfg(windows)]
pub(crate) const ENCODE_CHUNK_UNITS: usize = 256;

/// The most bytes one [`ClientEncoding::encode_chunks`] chunk holds: an ANSI
/// code page takes at most two bytes per UTF-16 unit, so four leave room.
#[cfg(windows)]
pub(crate) const ENCODE_CHUNK_BYTES: usize = ENCODE_CHUNK_UNITS * 4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_capacity_overflow_is_a_conversion_error() {
        assert_eq!(
            zeroed_buffer::<u8>(usize::MAX).unwrap_err(),
            ConvError::Internal
        );
        assert!(zeroed_buffer::<u8>(0).unwrap().is_empty());
    }

    #[test]
    fn utf8_and_ascii_borrow_the_input() {
        for code_page in [65001, 1252, 932] {
            let encoding = ClientEncoding::for_code_page(code_page).unwrap();
            assert!(encoding.is_ascii_compatible());
            for text in ["", "ascii\0with nul"] {
                let encoded = encoding.encode(text).unwrap();
                assert!(matches!(encoded.bytes, Cow::Borrowed(_)));
                assert_eq!(&*encoded.bytes, text.as_bytes());
                assert!(!encoded.had_loss);
                assert!(matches!(
                    encoding.decode(text.as_bytes()).unwrap(),
                    Cow::Borrowed(_)
                ));
            }
        }
        let text = "é😀";
        assert!(matches!(
            ClientEncoding::UTF8.encode(text).unwrap().bytes,
            Cow::Borrowed(_)
        ));
        assert!(ClientEncoding::for_code_page(u32::MAX).is_none());
    }

    #[test]
    fn utf8_boundaries_and_strict_decoding() {
        let encoding = ClientEncoding::UTF8;
        let bytes = "Aé😀\0Z".as_bytes();
        for (capacity, expected) in [
            (0, 0),
            (1, 1),
            (2, 1),
            (3, 3),
            (6, 3),
            (7, 7),
            (8, 8),
            (usize::MAX, 9),
        ] {
            assert_eq!(encoding.prefix_len(bytes, capacity).unwrap(), expected);
        }
        for bytes in [&b"\xff"[..], &b"\xc3"[..], &b"\xed\xa0\x80"[..]] {
            assert_eq!(
                encoding.decode(bytes).unwrap_err(),
                ConvError::InvalidCharacterValue
            );
            assert_eq!(
                encoding.prefix_len(bytes, 1).unwrap_err(),
                ConvError::InvalidCharacterValue
            );
        }
    }

    #[test]
    fn client_byte_offsets_round_up_to_source_character_boundaries() {
        let encoding = ClientEncoding::for_code_page(932).unwrap();
        let text = "AあB";
        for (offset, expected) in [
            (0, 0),
            (1, 1),
            (2, "Aあ".len()),
            (3, "Aあ".len()),
            (4, text.len()),
            (usize::MAX, text.len()),
        ] {
            assert_eq!(
                encoding.utf8_offset_for_client_bytes(text, offset).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn measured_characters_match_encoding_each_one_alone() {
        for code_page in [65001, 1252, 1251, 932] {
            let encoding = ClientEncoding::for_code_page(code_page).unwrap();
            for ch in ['A', '\0', 'é', '€', 'あ', '✓', '😀', 'Ā', '\u{fffd}'] {
                let alone = ch.to_string();
                let encoded = encoding.encode(&alone).unwrap();
                assert_eq!(
                    encoding.measure_char(ch).unwrap(),
                    (encoded.bytes.len(), encoded.had_loss),
                    "{ch:?} on {code_page}"
                );
            }
        }
    }

    /// The walk decodes through a stack buffer a block at a time; the long
    /// texts here take several blocks, and each ends malformed.
    #[test]
    fn encoded_text_visits_its_decoded_characters_in_order() {
        let long = "あ😀A".repeat(150);
        let mut utf16: Vec<u8> = long.encode_utf16().flat_map(u16::to_le_bytes).collect();
        utf16.extend_from_slice(&[0x00, 0xd8, 0x41]);
        let mut shift_jis = encoding_rs::SHIFT_JIS.encode(&long).0.into_owned();
        shift_jis.push(0x82);
        let oem = b"\x80\xff A".repeat(100);
        for (bytes, encoding) in [
            (&utf16[..], ResolvedEncoding::from(encoding_rs::UTF_16LE)),
            (&shift_jis[..], encoding_rs::SHIFT_JIS.into()),
            (&oem[..], ResolvedEncoding::Oem437),
        ] {
            let text = ClientText::Encoded(bytes, encoding);
            let expected: Vec<char> = text.decoded().chars().collect();
            let mut visited = Vec::new();
            assert_eq!(
                text.try_for_each_char(|ch| {
                    visited.push(ch);
                    Ok(ControlFlow::<()>::Continue(()))
                }),
                Ok(ControlFlow::Continue(()))
            );
            assert_eq!(visited, expected, "{}", encoding.name());
            let mut count = 0;
            assert_eq!(
                text.try_for_each_char(|_| {
                    count += 1;
                    Ok(if count == expected.len() - 1 {
                        ControlFlow::Break(count)
                    } else {
                        ControlFlow::Continue(())
                    })
                }),
                Ok(ControlFlow::Break(expected.len() - 1))
            );
            assert_eq!(count, expected.len() - 1);
        }
    }

    #[test]
    fn cp1252_round_trip_and_single_byte_boundaries() {
        let encoding = ClientEncoding::for_code_page(1252).unwrap();
        let text = "é €\0Z";
        let bytes = b"\xe9 \x80\0Z";
        let encoded = encoding.encode(text).unwrap();
        assert_eq!(&*encoded.bytes, bytes);
        assert!(!encoded.had_loss);
        assert_eq!(encoding.decode(bytes).unwrap(), text);
        for capacity in 0..=bytes.len() + 1 {
            assert_eq!(
                encoding.prefix_len(bytes, capacity).unwrap(),
                capacity.min(bytes.len())
            );
        }
    }

    #[test]
    fn unmappable_characters_use_native_substitution() {
        let encoding = ClientEncoding::for_code_page(1252).unwrap();
        let encoded = encoding.encode("A漢\0Z").unwrap();
        #[cfg(not(target_env = "musl"))]
        assert_eq!(&*encoded.bytes, b"A?\0Z");
        #[cfg(target_env = "musl")]
        assert_eq!(&*encoded.bytes, b"A*\0Z");
        #[cfg(any(target_env = "gnu", target_env = "musl"))]
        assert!(!encoded.had_loss);
        #[cfg(not(any(target_env = "gnu", target_env = "musl")))]
        assert!(encoded.had_loss);
        assert!(!encoded.bytes.windows(2).any(|pair| pair == b"&#"));
    }

    #[test]
    fn cp932_round_trip_and_complete_character_prefixes() {
        let encoding = ClientEncoding::for_code_page(932).unwrap();
        let text = "AあB\0";
        let bytes = b"A\x82\xa0B\0";
        let encoded = encoding.encode(text).unwrap();
        assert_eq!(&*encoded.bytes, bytes);
        assert!(!encoded.had_loss);
        assert_eq!(encoding.decode(bytes).unwrap(), text);
        for (capacity, expected) in [
            (0, 0),
            (1, 1),
            (2, 1),
            (3, 3),
            (4, 4),
            (5, 5),
            (usize::MAX, 5),
        ] {
            assert_eq!(encoding.prefix_len(bytes, capacity).unwrap(), expected);
        }
        let consecutive = encoding.encode("あい").unwrap();
        assert_eq!(encoding.prefix_len(&consecutive.bytes, 3).unwrap(), 2);
        let large = encoding
            .encode(&"あ".repeat(200))
            .unwrap()
            .bytes
            .into_owned();
        assert_eq!(encoding.prefix_len(&large, 399).unwrap(), 398);
    }

    #[test]
    fn malformed_code_page_input_is_not_silently_dropped() {
        let encoding = ClientEncoding::for_code_page(932).unwrap();
        match encoding.decode(b"A\x82") {
            Ok(decoded) => {
                assert!(decoded.starts_with('A'));
                assert_eq!(decoded.chars().count(), 2);
            }
            Err(diag) => assert_eq!(diag, ConvError::InvalidCharacterValue),
        }
    }

    #[test]
    fn e2e_test_override_reports_invalid_values_instead_of_panicking() {
        use std::ffi::OsStr;

        assert_eq!(ClientEncoding::e2e_test_override(None), Ok(None));
        assert_eq!(
            ClientEncoding::e2e_test_override(Some(OsStr::new("65001"))),
            Ok(Some(ClientEncoding::UTF8))
        );
        for value in ["", "utf8", "-1", "4294967296", "99999"] {
            assert!(
                ClientEncoding::e2e_test_override(Some(OsStr::new(value))).is_err(),
                "{value:?}"
            );
        }
    }

    #[test]
    fn system_default_can_convert_ascii() {
        let encoding = ClientEncoding::system_default();
        assert_eq!(
            std::thread::spawn(ClientEncoding::system_default)
                .join()
                .unwrap(),
            encoding,
        );
        let encoded = encoding.encode("default\0encoding").unwrap();
        assert_eq!(
            encoding.decode(&encoded.bytes).unwrap(),
            "default\0encoding"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_keeps_default_best_fit_and_checks_lengths() {
        let encoding = ClientEncoding::for_code_page(1252).unwrap();
        let encoded = encoding.encode("Ā").unwrap();
        assert_eq!(&*encoded.bytes, b"A");
        assert!(!encoded.had_loss);
    }

    /// Multiple transliterated or unmappable characters inside a 32-character
    /// batch must encode identically to encoding each scalar on its own (guards
    /// against Apple's macOS 14/15 Citrus libiconv `do_conv` `off += total` bug).
    #[test]
    fn translit_batches_match_single_character_encoding() {
        let samples = [
            "ää_ä__ä___ä____ä_____ä______ä______________________".to_string(),
            "Gr\u{fc}\u{df}e \u{2713} \u{1F600} ".repeat(40),
        ];
        for code_page in [1252, 1251, 932] {
            let encoding = ClientEncoding::for_code_page(code_page).unwrap();
            for sample in &samples {
                let whole = encoding.encode(sample).unwrap();
                let mut per_char = Vec::new();
                let mut per_char_loss = false;
                let mut scalar = [0; 4];
                for ch in sample.chars() {
                    let piece = encoding.encode(ch.encode_utf8(&mut scalar)).unwrap();
                    per_char.extend_from_slice(&piece.bytes);
                    per_char_loss |= piece.had_loss;
                }
                assert_eq!(
                    whole.bytes.as_ref(),
                    per_char.as_slice(),
                    "code page {code_page}, sample {sample:?}"
                );
                assert_eq!(
                    whole.had_loss, per_char_loss,
                    "loss flag mismatch on code page {code_page}"
                );
            }
        }
    }
}

impl ClientEncoding {
    pub(crate) const UTF8: Self = Self(65001);

    /// Match `InitDbcCodePages` / `SystemLocale::AnsiCP`, not a server code page.
    pub(crate) fn system_default() -> Self {
        // Native SystemLocale::Singleton captures the locale on its first use.
        static DEFAULT: std::sync::OnceLock<ClientEncoding> = std::sync::OnceLock::new();
        *DEFAULT.get_or_init(platform::system_default)
    }

    /// The encoding a new connection captures. Errors only for an invalid
    /// e2e-test override, which `SQLAllocHandle(DBC)` reports as a diagnostic.
    pub(crate) fn for_new_connection() -> Result<Self, String> {
        #[cfg(feature = "e2e-test-client-code-page")]
        if let Some(encoding) =
            Self::e2e_test_override(std::env::var_os(E2E_TEST_CLIENT_CODE_PAGE).as_deref())?
        {
            return Ok(encoding);
        }
        Ok(Self::system_default())
    }

    #[cfg(any(test, feature = "e2e-test-client-code-page"))]
    fn e2e_test_override(value: Option<&std::ffi::OsStr>) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(None);
        };
        value
            .to_str()
            .and_then(|code_page| code_page.parse::<u32>().ok())
            .and_then(Self::for_code_page)
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "{E2E_TEST_CLIENT_CODE_PAGE} must name a supported code page, not {value:?}"
                )
            })
    }

    pub(crate) fn is_utf8(self) -> bool {
        self == Self::UTF8
    }

    pub(crate) fn code_page(self) -> u32 {
        self.0
    }

    pub(crate) fn is_ascii_compatible(self) -> bool {
        self.0 != 12000
    }

    pub(crate) fn encode(self, text: &str) -> Result<ClientEncoded<'_>, ConvError> {
        if self.is_utf8() || (self.is_ascii_compatible() && text.is_ascii()) {
            return Ok(ClientEncoded {
                bytes: Cow::Borrowed(text.as_bytes()),
                had_loss: false,
            });
        }
        #[cfg(test)]
        test_support::check(test_support::Call::Encode)?;
        let (bytes, had_loss) = platform::encode(self, text)?;
        Ok(ClientEncoded {
            bytes: Cow::Owned(bytes),
            had_loss,
        })
    }

    pub(crate) fn decode(self, bytes: &[u8]) -> Result<Cow<'_, str>, ConvError> {
        if self.is_utf8() || (self.is_ascii_compatible() && bytes.is_ascii()) {
            return std::str::from_utf8(bytes)
                .map(Cow::Borrowed)
                .map_err(|error| {
                    tracing::error!(%error, "Invalid UTF-8 application character value");
                    ConvError::InvalidCharacterValue
                });
        }
        platform::decode(self, bytes).map(Cow::Owned)
    }

    /// What [`Self::encode`] makes of `ch` alone: its length in bytes and
    /// whether it took the code page's default.
    pub(crate) fn measure_char(self, ch: char) -> Result<(usize, bool), ConvError> {
        #[cfg(windows)]
        if !self.is_utf8() && !(self.is_ascii_compatible() && ch.is_ascii()) {
            #[cfg(test)]
            test_support::check(test_support::Call::Encode)?;
            return platform::encode_char(self, ch);
        }
        let mut utf8 = [0; 4];
        let encoded = self.encode(ch.encode_utf8(&mut utf8))?;
        Ok((encoded.bytes.len(), encoded.had_loss))
    }

    /// Returns the source UTF-8 offset after the client-encoded byte offset.
    /// An offset inside a multibyte character consumes that whole character;
    /// decoding a byte suffix at that position would fail or corrupt the carry.
    pub(crate) fn utf8_offset_for_client_bytes(
        self,
        text: &str,
        byte_offset: usize,
    ) -> Result<usize, ConvError> {
        if byte_offset == 0 {
            return Ok(0);
        }
        let mut encoded_bytes = 0_usize;
        for (source_offset, character) in text.char_indices() {
            let (length, _) = self.measure_char(character)?;
            encoded_bytes = encoded_bytes.saturating_add(length);
            if encoded_bytes >= byte_offset {
                return Ok(source_offset + character.len_utf8());
            }
        }
        Ok(text.len())
    }

    /// Bound-column truncation only. Resumable SQLGetData byte offsets need not
    /// fall on character boundaries and must not use this operation.
    pub(crate) fn prefix_len(self, bytes: &[u8], capacity: usize) -> Result<usize, ConvError> {
        let capacity = capacity.min(bytes.len());
        if self.is_utf8() {
            let text = self.decode(bytes)?;
            let mut end = capacity;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            return Ok(end);
        }
        if self.is_ascii_compatible() && bytes.is_ascii() {
            return Ok(capacity);
        }
        #[cfg(test)]
        test_support::check(test_support::Call::Prefix)?;
        platform::prefix_len(self, bytes, capacity)
    }

    /// Whether `bytes` from a column that `column` decodes come back unchanged,
    /// and without loss, from decoding and re-encoding them for this client.
    /// Only a column in this same single-byte code page can, and only through
    /// bytes whose own round trip does. Those are found once per code page by
    /// running the codecs themselves, so the answer holds whatever the platform
    /// converter does.
    pub(crate) fn passes_through(self, column: ResolvedEncoding, bytes: &[u8]) -> bool {
        static ROUND_TRIPS: [OnceLock<[u64; 4]>; SINGLE_BYTE_CODE_PAGES.len()] =
            [const { OnceLock::new() }; SINGLE_BYTE_CODE_PAGES.len()];
        let Some(index) = SINGLE_BYTE_CODE_PAGES.iter().position(|&cp| cp == self.0) else {
            return false;
        };
        if single_byte_code_page(column) != Some(self.0) {
            return false;
        }
        let round_trips = ROUND_TRIPS[index].get_or_init(|| {
            let mut set = [0_u64; 4];
            for byte in 0..=u8::MAX {
                let source = [byte];
                let (text, _) = column.decode_without_bom_handling(&source);
                if platform::encode(self, &text)
                    .is_ok_and(|(encoded, had_loss)| !had_loss && encoded == source)
                {
                    set[usize::from(byte / 64)] |= 1 << (byte % 64);
                }
            }
            set
        });
        bytes
            .iter()
            .all(|&byte| round_trips[usize::from(byte / 64)] & (1 << (byte % 64)) != 0)
    }

    #[cfg(any(test, feature = "e2e-test-client-code-page"))]
    pub(crate) fn for_code_page(code_page: u32) -> Option<Self> {
        platform::for_code_page(code_page)
    }
}

#[cfg(windows)]
impl ClientEncoding {
    /// Encodes `text` for this client a chunk at a time through stack buffers,
    /// handing each chunk's bytes to `sink`, and returns whether any character
    /// took the code page's default. The chunks concatenate to what
    /// [`Self::encode`] returns for the decoded text: `WideCharToMultiByte`
    /// maps each character on its own, and no chunk ends inside a surrogate
    /// pair. The ANSI code pages give a pair two default characters either
    /// way, but keeping it whole holds whatever a code page does with one.
    pub(crate) fn encode_chunks(
        self,
        text: ClientText<'_>,
        mut sink: impl FnMut(&[u8]) -> Result<(), ConvError>,
    ) -> Result<bool, ConvError> {
        #[cfg(test)]
        test_support::check(test_support::Call::Encode)?;
        self.chunked(text, &mut sink)
    }

    /// [`Self::encode_chunks`] again over a text it already encoded once, to
    /// copy bytes it measured; it is not another conversion of the value.
    pub(crate) fn reencode_chunks(
        self,
        text: ClientText<'_>,
        mut sink: impl FnMut(&[u8]) -> Result<(), ConvError>,
    ) -> Result<bool, ConvError> {
        self.chunked(text, &mut sink)
    }

    fn chunked(
        self,
        text: ClientText<'_>,
        sink: &mut impl FnMut(&[u8]) -> Result<(), ConvError>,
    ) -> Result<bool, ConvError> {
        let mut chunks = Utf16Chunks {
            units: [0; ENCODE_CHUNK_UNITS],
            filled: 0,
            out: [0; ENCODE_CHUNK_BYTES],
            had_loss: false,
        };
        match text {
            ClientText::Str(text) => {
                for unit in text.encode_utf16() {
                    chunks.units[chunks.filled] = unit;
                    chunks.filled += 1;
                    if chunks.filled == ENCODE_CHUNK_UNITS {
                        chunks.flush(self, sink)?;
                    }
                }
            }
            ClientText::Encoded(mut bytes, encoding) => {
                let mut decoder =
                    crate::api::util::StackDecoder::new(encoding).ok_or(ConvError::Internal)?;
                loop {
                    let (result, read, written, _) =
                        <u16 as crate::api::util::DecodedUnit>::decode_last(
                            &mut decoder,
                            bytes,
                            &mut chunks.units[chunks.filled..],
                        );
                    bytes = &bytes[read..];
                    chunks.filled += written;
                    if result == encoding_rs::CoderResult::InputEmpty {
                        break;
                    }
                    chunks.flush(self, sink)?;
                }
            }
        }
        if chunks.filled > 0 {
            let filled = chunks.filled;
            chunks.encode(self, filled, sink)?;
        }
        Ok(chunks.had_loss)
    }
}

/// UTF-16 waiting to be encoded, and the stack buffer its bytes go through.
#[cfg(windows)]
struct Utf16Chunks {
    units: [u16; ENCODE_CHUNK_UNITS],
    filled: usize,
    out: [u8; ENCODE_CHUNK_BYTES],
    had_loss: bool,
}

#[cfg(windows)]
impl Utf16Chunks {
    /// Encodes the pending units, except a trailing high surrogate, which is
    /// kept to be encoded with the low surrogate that follows it.
    fn flush(
        &mut self,
        encoding: ClientEncoding,
        sink: &mut impl FnMut(&[u8]) -> Result<(), ConvError>,
    ) -> Result<(), ConvError> {
        let kept = usize::from(
            self.filled > 0 && crate::api::util::is_high_surrogate(self.units[self.filled - 1]),
        );
        let ready = self.filled - kept;
        if ready > 0 {
            self.encode(encoding, ready, sink)?;
        }
        self.units.copy_within(ready..self.filled, 0);
        self.filled = kept;
        Ok(())
    }

    fn encode(
        &mut self,
        encoding: ClientEncoding,
        units: usize,
        sink: &mut impl FnMut(&[u8]) -> Result<(), ConvError>,
    ) -> Result<(), ConvError> {
        let (written, loss) =
            platform::encode_units(encoding, &self.units[..units], &mut self.out)?;
        self.had_loss |= loss;
        sink(&self.out[..written])
    }
}

#[cfg(test)]
// Native-service failures must not depend on process-wide locale or resource exhaustion.
pub(crate) mod test_support {
    use super::ConvError;
    use std::cell::Cell;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Call {
        Encode,
        Prefix,
    }

    thread_local! {
        static FAILURE: Cell<Option<(Call, usize)>> = const { Cell::new(None) };
    }

    pub(crate) fn with_failure<T>(call: Call, after: usize, run: impl FnOnce() -> T) -> T {
        struct Restore(Option<(Call, usize)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                FAILURE.set(self.0);
            }
        }
        let _restore = Restore(FAILURE.replace(Some((call, after))));
        let result = run();
        assert!(
            FAILURE.get().is_none(),
            "native codec failure was not reached"
        );
        result
    }

    pub(super) fn check(call: Call) -> Result<(), ConvError> {
        match FAILURE.get() {
            Some((target, remaining)) if target == call => {
                if remaining == 0 {
                    FAILURE.set(None);
                    return Err(ConvError::Internal);
                }
                FAILURE.set(Some((target, remaining - 1)));
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn zeroed_buffer<T: Default + Clone>(len: usize) -> Result<Vec<T>, ConvError> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(len).map_err(|error| {
        tracing::error!(%error, len, "Allocating client encoding buffer failed");
        ConvError::Internal
    })?;
    buffer.resize(len, T::default());
    Ok(buffer)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::ffi::CStr;

    #[cfg(not(target_os = "macos"))]
    use libc::{iconv, iconv_close, iconv_open};

    // libc's Apple declarations are deprecated, but Darwin's system libiconv
    // is the converter used by native ODBC, not an added package dependency.
    #[cfg(target_os = "macos")]
    #[link(name = "iconv")]
    unsafe extern "C" {
        fn iconv_open(to: *const libc::c_char, from: *const libc::c_char) -> libc::iconv_t;
        fn iconv(
            cd: libc::iconv_t,
            input: *mut *mut libc::c_char,
            input_left: *mut usize,
            output: *mut *mut libc::c_char,
            output_left: *mut usize,
        ) -> usize;
        fn iconv_close(cd: libc::iconv_t) -> libc::c_int;
    }

    fn charset(encoding: ClientEncoding, transliterate: bool) -> Result<&'static CStr, ConvError> {
        macro_rules! name {
            ($plain:expr, $translit:expr) => {
                if cfg!(target_env = "musl") || !transliterate {
                    $plain
                } else {
                    $translit
                }
            };
        }
        // LocalizationImpl.hpp cp_iconv::g_cp_iconv: retain true ISO-8859
        // mappings, rather than WHATWG aliases such as ISO-8859-1 => CP1252.
        Ok(match encoding.0 {
            65001 => c"UTF-8",
            12000 => c"UTF-32LE",
            437 => name!(c"CP437", c"CP437//TRANSLIT"),
            850 => name!(c"CP850", c"CP850//TRANSLIT"),
            874 => name!(c"CP874", c"CP874//TRANSLIT"),
            932 => name!(c"CP932", c"CP932//TRANSLIT"),
            936 => name!(c"CP936", c"CP936//TRANSLIT"),
            949 => name!(c"CP949", c"CP949//TRANSLIT"),
            950 => name!(c"CP950", c"CP950//TRANSLIT"),
            1250 => name!(c"CP1250", c"CP1250//TRANSLIT"),
            1251 => name!(c"CP1251", c"CP1251//TRANSLIT"),
            1252 => name!(c"CP1252", c"CP1252//TRANSLIT"),
            1253 => name!(c"CP1253", c"CP1253//TRANSLIT"),
            1254 => name!(c"CP1254", c"CP1254//TRANSLIT"),
            1255 => name!(c"CP1255", c"CP1255//TRANSLIT"),
            1256 => name!(c"CP1256", c"CP1256//TRANSLIT"),
            1257 => name!(c"CP1257", c"CP1257//TRANSLIT"),
            1258 => name!(c"CP1258", c"CP1258//TRANSLIT"),
            54936 => name!(c"GB18030", c"GB18030//TRANSLIT"),
            28591 => name!(c"ISO8859-1", c"ISO8859-1//TRANSLIT"),
            28592 => name!(c"ISO8859-2", c"ISO8859-2//TRANSLIT"),
            28593 => name!(c"ISO8859-3", c"ISO8859-3//TRANSLIT"),
            28594 => name!(c"ISO8859-4", c"ISO8859-4//TRANSLIT"),
            28595 => name!(c"ISO8859-5", c"ISO8859-5//TRANSLIT"),
            28596 => name!(c"ISO8859-6", c"ISO8859-6//TRANSLIT"),
            28597 => name!(c"ISO8859-7", c"ISO8859-7//TRANSLIT"),
            28598 => name!(c"ISO8859-8", c"ISO8859-8//TRANSLIT"),
            28599 => name!(c"ISO8859-9", c"ISO8859-9//TRANSLIT"),
            28603 => name!(c"ISO8859-13", c"ISO8859-13//TRANSLIT"),
            28605 => name!(c"ISO8859-15", c"ISO8859-15//TRANSLIT"),
            _ => return Err(ConvError::Internal),
        })
    }

    fn from_codeset(codeset: &[u8]) -> ClientEncoding {
        for (alias, cp) in [
            (&b"utf8"[..], 65001),
            (&b"UTF-8"[..], 65001),
            (&b"BIG5"[..], 950),
            (&b"BIG5-HKSCS"[..], 950),
            (&b"gb18030"[..], 54936),
            (&b"gb2312"[..], 936),
            (&b"gbk"[..], 936),
            (&b"UTF-32LE"[..], 12000),
        ] {
            if codeset.eq_ignore_ascii_case(alias) {
                return ClientEncoding(cp);
            }
        }
        for cp in [
            437, 850, 874, 932, 936, 949, 950, 1250, 1251, 1252, 1253, 1254, 1255, 1256, 1257, 1258,
        ] {
            if charset(ClientEncoding(cp), false)
                .is_ok_and(|name| codeset.eq_ignore_ascii_case(name.to_bytes()))
            {
                return ClientEncoding(cp);
            }
        }
        for prefix in [
            &b"ISO-8859-"[..],
            &b"8859_"[..],
            &b"ISO8859-"[..],
            &b"ISO8859"[..],
            &b"ISO_8859-"[..],
            &b"ISO_8859_"[..],
        ] {
            if codeset
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            {
                let cp = match codeset.get(prefix.len()..) {
                    Some(b"1") => 28591,
                    Some(b"2") => 28592,
                    Some(b"3") => 28593,
                    Some(b"4") => 28594,
                    Some(b"5") => 28595,
                    Some(b"6") => 28596,
                    Some(b"7") => 28597,
                    Some(b"8") => 28598,
                    Some(b"9") => 28599,
                    Some(b"13") => 28603,
                    Some(b"15") => 28605,
                    _ => continue,
                };
                return ClientEncoding(cp);
            }
        }
        ClientEncoding::UTF8
    }

    pub(super) fn system_default() -> ClientEncoding {
        // SAFETY: nl_langinfo returns a NUL-terminated borrowed codeset name.
        // Read it immediately; never call setlocale or retain the pointer.
        let codeset = unsafe { libc::nl_langinfo(libc::CODESET) };
        if codeset.is_null() {
            return ClientEncoding::UTF8;
        }
        // SAFETY: The non-null result of nl_langinfo is NUL-terminated.
        from_codeset(unsafe { CStr::from_ptr(codeset) }.to_bytes())
    }

    struct Converter(libc::iconv_t);

    struct Converted {
        read: usize,
        written: usize,
        error: Option<std::io::Error>,
    }

    impl Converter {
        fn open(to: &CStr, from: &CStr) -> Result<Self, ConvError> {
            // SAFETY: Both names are valid NUL-terminated strings. The returned
            // descriptor is owned exclusively by this value and closed in Drop.
            let cd = unsafe { iconv_open(to.as_ptr(), from.as_ptr()) };
            if cd == usize::MAX as libc::iconv_t {
                let error = std::io::Error::last_os_error();
                tracing::error!(%error, ?to, ?from, "iconv_open failed");
                return Err(ConvError::Internal);
            }
            Ok(Self(cd))
        }

        fn convert(&mut self, input: Option<&[u8]>, output: &mut [u8]) -> Converted {
            let flush = input.is_none();
            let input = input.unwrap_or_default();
            let mut input_ptr = input.as_ptr().cast::<libc::c_char>().cast_mut();
            let mut output_ptr = output.as_mut_ptr().cast::<libc::c_char>();
            let mut input_left = input.len();
            let mut output_left = output.len();
            // SAFETY: iconv only reads input, writes within output, and adjusts
            // these local pointers/counts. This descriptor is not shared.
            let result = unsafe {
                iconv(
                    self.0,
                    if flush {
                        std::ptr::null_mut()
                    } else {
                        &mut input_ptr
                    },
                    &mut input_left,
                    &mut output_ptr,
                    &mut output_left,
                )
            };
            Converted {
                read: input.len() - input_left,
                written: output.len() - output_left,
                error: (result == usize::MAX).then(std::io::Error::last_os_error),
            }
        }

        fn reset(&mut self) {
            // SAFETY: Passing NULL buffers resets shift state per POSIX iconv(3).
            unsafe {
                iconv(
                    self.0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        }
    }

    impl Drop for Converter {
        fn drop(&mut self) {
            // SAFETY: This value owns a successfully opened descriptor.
            if unsafe { iconv_close(self.0) } != 0 {
                let error = std::io::Error::last_os_error();
                tracing::error!(%error, "iconv_close failed");
            }
        }
    }

    fn convert_all(
        input: &[u8],
        to: &CStr,
        from: &CStr,
        source_text: Option<&str>,
    ) -> Result<(Vec<u8>, bool), ConvError> {
        let mut size = input.len().max(16);
        'retry: loop {
            let mut output = zeroed_buffer(size)?;
            let mut converter = Converter::open(to, from)?;
            let mut read = 0;
            let mut written = 0;
            let mut loss = false;
            loop {
                let mut remaining = input.get(read..).ok_or(ConvError::Internal)?;
                if cfg!(target_os = "macos")
                    && let Some(text) = source_text
                    && let Some(ch) = text.get(read..).and_then(|s| s.chars().next())
                {
                    // Apple's macOS 14/15 Citrus libiconv (`citrus_iconv_std.c` `do_conv`)
                    // advances `off += total` instead of `off = total` when `//TRANSLIT`
                    // maps more than one character in a 32-character batch, corrupting
                    // output and reading past `csid[32]`/`idx[32]`. Feeding one scalar
                    // at a time keeps `*cnt == 1` so the loop exits after one iteration.
                    remaining = &remaining[..ch.len_utf8()];
                }
                let tail = output.get_mut(written..).ok_or(ConvError::Internal)?;
                let converted = converter.convert(Some(remaining), tail);
                read += converted.read;
                written += converted.written;
                // Globalization.h::EncodingConverter::Convert ignores successful
                // nonreversible counts; only its AddDefault recovery reports loss.
                if let Some(error) = converted.error {
                    if error.raw_os_error() == Some(libc::E2BIG) {
                        // Restart from complete input after growing the output.
                        size = size.checked_mul(2).ok_or(ConvError::Internal)?;
                        continue 'retry;
                    }
                    if error.raw_os_error() == Some(libc::EILSEQ)
                        && let Some(text) = source_text
                    {
                        let ch = text
                            .get(read..)
                            .and_then(|s| s.chars().next())
                            .ok_or(ConvError::Internal)?;
                        // Globalization.h EncodingConverter::Convert replaces
                        // one UTF-16 unit at a time if transliteration fails.
                        let replacements = ch.len_utf16();
                        if output.len() - written < replacements {
                            size = size.checked_mul(2).ok_or(ConvError::Internal)?;
                            continue 'retry;
                        }
                        output
                            .get_mut(written..written + replacements)
                            .ok_or(ConvError::Internal)?
                            .fill(b'?');
                        written += replacements;
                        read += ch.len_utf8();
                        converter.reset();
                        loss = true;
                        tracing::trace!(%error, ?to, offset = read, "Substituting unrepresentable client character");
                        continue;
                    }
                    tracing::error!(%error, ?to, ?from, offset = read, "iconv failed");
                    return Err(match error.raw_os_error() {
                        Some(libc::EILSEQ | libc::EINVAL) => ConvError::InvalidCharacterValue,
                        _ => ConvError::Internal,
                    });
                }
                if read < input.len() && converted.read > 0 {
                    continue;
                }
                break;
            }
            if read != input.len() {
                tracing::error!(?to, ?from, "iconv did not consume the complete input");
                return Err(ConvError::Internal);
            }
            // CP1258's glibc decoder buffers a base character to combine it
            // with a following tone mark. Flush even these stateless encodings.
            let tail = output.get_mut(written..).ok_or(ConvError::Internal)?;
            let flushed = converter.convert(None, tail);
            if let Some(error) = flushed.error {
                if error.raw_os_error() == Some(libc::E2BIG) {
                    size = size.checked_mul(2).ok_or(ConvError::Internal)?;
                    continue;
                }
                tracing::error!(%error, ?to, ?from, "iconv flush failed");
                return Err(ConvError::Internal);
            }
            output.truncate(written + flushed.written);
            return Ok((output, loss));
        }
    }

    pub(super) fn encode(
        encoding: ClientEncoding,
        text: &str,
    ) -> Result<(Vec<u8>, bool), ConvError> {
        convert_all(
            text.as_bytes(),
            charset(encoding, true)?,
            c"UTF-8",
            Some(text),
        )
    }

    pub(super) fn decode(encoding: ClientEncoding, bytes: &[u8]) -> Result<String, ConvError> {
        let (converted, _) = convert_all(bytes, c"UTF-8", charset(encoding, false)?, None)?;
        String::from_utf8(converted).map_err(|error| {
            tracing::error!(%error, code_page = encoding.0, "iconv returned invalid UTF-8");
            ConvError::InvalidCharacterValue
        })
    }

    pub(super) fn prefix_len(
        encoding: ClientEncoding,
        bytes: &[u8],
        capacity: usize,
    ) -> Result<usize, ConvError> {
        if !matches!(encoding.0, 932 | 936 | 949 | 950 | 54936 | 12000) {
            return Ok(capacity);
        }
        let mut converter = Converter::open(c"UTF-32LE", charset(encoding, false)?)?;
        let mut consumed = 0;
        let mut output = [0_u8; 256];
        while consumed < capacity {
            let input = bytes.get(consumed..capacity).ok_or(ConvError::Internal)?;
            let converted = converter.convert(Some(input), &mut output);
            consumed += converted.read;
            match converted.error {
                None => return Ok(consumed),
                Some(error) if error.raw_os_error() == Some(libc::EINVAL) => {
                    // Only a truncated final character is expected here.
                    if capacity < bytes.len() {
                        return Ok(consumed);
                    }
                    tracing::error!(%error, code_page = encoding.0, "Incomplete encoded character");
                    return Err(ConvError::InvalidCharacterValue);
                }
                Some(error) if error.raw_os_error() == Some(libc::E2BIG) && converted.read != 0 => {
                }
                Some(error) => {
                    tracing::error!(%error, code_page = encoding.0, "iconv boundary scan failed");
                    return Err(ConvError::InvalidCharacterValue);
                }
            }
        }
        Ok(consumed)
    }

    #[cfg(any(test, feature = "e2e-test-client-code-page"))]
    pub(super) fn for_code_page(code_page: u32) -> Option<ClientEncoding> {
        let encoding = ClientEncoding(code_page);
        charset(encoding, false).ok()?;
        Some(encoding)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn supported_iso_codesets_round_trip_without_windows_aliases() {
            for (suffix, code_page) in [
                (1, 28591),
                (2, 28592),
                (3, 28593),
                (4, 28594),
                (5, 28595),
                (6, 28596),
                (7, 28597),
                (8, 28598),
                (9, 28599),
                (13, 28603),
                (15, 28605),
            ] {
                let name = format!("ISO8859-{suffix}");
                assert_eq!(from_codeset(name.as_bytes()), ClientEncoding(code_page));
                let encoding = for_code_page(code_page).unwrap();
                let encoded = encoding.encode("\u{a0}").unwrap();
                assert_eq!(&*encoded.bytes, b"\xa0");
                assert!(!encoded.had_loss);
                assert_eq!(encoding.decode(&encoded.bytes).unwrap(), "\u{a0}");
            }
            for name in [b"ISO8859-0".as_slice(), b"ISO8859-10", b"ISO8859-"] {
                assert_eq!(from_codeset(name), ClientEncoding::UTF8);
            }
        }

        #[test]
        fn invalid_converter_names_report_internal_conversion_errors() {
            for (to, from) in [
                (c"unsupported-client-encoding", c"UTF-8"),
                (c"UTF-8", c"unsupported-client-encoding"),
            ] {
                assert_eq!(
                    convert_all(b"A", to, from, None).unwrap_err(),
                    ConvError::Internal
                );
            }
            let encoding = ClientEncoding(u32::MAX);
            assert_eq!(encoding.encode("é").unwrap_err(), ConvError::Internal);
            assert_eq!(encoding.decode(b"\xe9").unwrap_err(), ConvError::Internal);
            assert_eq!(
                encoding.utf8_offset_for_client_bytes("é", 1).unwrap_err(),
                ConvError::Internal
            );
        }

        #[test]
        fn malformed_multibyte_prefixes_report_character_errors() {
            for (code_page, bytes) in [(932, b"A\x82".as_slice()), (12000, b"A\0\0".as_slice())] {
                let encoding = for_code_page(code_page).unwrap();
                assert_eq!(
                    encoding.prefix_len(bytes, bytes.len()).unwrap_err(),
                    ConvError::InvalidCharacterValue
                );
            }
            let encoding = for_code_page(12000).unwrap();
            let invalid_scalar = b"\0\xd8\0\0";
            assert_eq!(
                encoding
                    .prefix_len(invalid_scalar, invalid_scalar.len())
                    .unwrap_err(),
                ConvError::InvalidCharacterValue
            );
            assert_eq!(
                encoding.decode(invalid_scalar).unwrap_err(),
                ConvError::InvalidCharacterValue
            );
        }

        #[test]
        fn locale_aliases_and_native_utf8_fallback() {
            for codeset in [
                b"C".as_slice(),
                b"POSIX",
                b"ANSI_X3.4-1968",
                b"US-ASCII",
                b"SHIFT_JIS",
                b"eucJP",
                b"unknown",
            ] {
                assert_eq!(from_codeset(codeset), ClientEncoding::UTF8);
            }
            for (codeset, cp) in [
                (b"cp1252".as_slice(), 1252),
                (b"CP932", 932),
                (b"BIG5-HKSCS", 950),
                (b"gb2312", 936),
                (b"GB18030", 54936),
                (b"iso-8859-1", 28591),
                (b"8859_1", 28591),
                (b"ISO8859-1", 28591),
                (b"ISO88591", 28591),
                (b"ISO_8859-1", 28591),
                (b"ISO_8859_1", 28591),
                (b"ISO-8859-13", 28603),
                (b"ISO-8859-15", 28605),
                (b"UTF-32LE", 12000),
            ] {
                assert_eq!(from_codeset(codeset), ClientEncoding(cp));
            }
        }

        #[test]
        fn iso8859_1_is_not_windows1252() {
            let encoding = for_code_page(28591).unwrap();
            assert_eq!(encoding.decode(b"\x80").unwrap(), "\u{80}");
            assert_eq!(&*encoding.encode("\u{80}").unwrap().bytes, b"\x80");
            assert_eq!(for_code_page(1252).unwrap().decode(b"\x80").unwrap(), "€");
        }

        #[test]
        fn utf32le_does_not_borrow_ascii_or_split_units() {
            let encoding = for_code_page(12000).unwrap();
            assert!(!encoding.is_ascii_compatible());
            let encoded = encoding.encode("A\0😀").unwrap();
            assert!(matches!(encoded.bytes, Cow::Owned(_)));
            assert_eq!(encoded.bytes.len(), 12);
            assert_eq!(encoding.decode(&encoded.bytes).unwrap(), "A\0😀");
            for capacity in 0..=12 {
                assert_eq!(
                    encoding.prefix_len(&encoded.bytes, capacity).unwrap(),
                    capacity / 4 * 4
                );
            }
            assert_eq!(&*encoding.encode("").unwrap().bytes, b"");
            assert_eq!(encoding.decode(b"").unwrap(), "");
        }

        #[test]
        fn gb18030_preserves_multibyte_character_boundaries() {
            let encoding = for_code_page(54936).unwrap();
            // U+0100 uses a four-byte GB18030 sequence supported by older
            // platform tables that do not include supplementary mappings.
            let encoded: &[u8] = b"A\x81\x30\x8b\x38B";
            let character_start = 1;
            let character_end = 5;
            let decoded = encoding
                .decode(encoded)
                .unwrap_or_else(|_| panic!("GB18030 failed to decode {encoded:02x?}"));
            assert_eq!(decoded, "AĀB", "encoded bytes: {encoded:02x?}");

            for capacity in character_start..character_end {
                let prefix_len = encoding.prefix_len(encoded, capacity).unwrap_or_else(|_| {
                    panic!("GB18030 prefix scan failed at capacity {capacity} for {encoded:02x?}")
                });
                assert_eq!(
                    prefix_len, character_start,
                    "capacity {capacity}, character range {character_start}..{character_end}, bytes {encoded:02x?}"
                );
            }
            assert_eq!(
                encoding
                    .prefix_len(encoded, character_end)
                    .unwrap_or_else(|_| {
                        panic!(
                            "GB18030 prefix scan failed at complete-character boundary {character_end} for {encoded:02x?}"
                        )
                    }),
                character_end,
                "complete-character boundary, bytes {encoded:02x?}"
            );
            assert_eq!(
                encoding
                    .prefix_len(encoded, encoded.len())
                    .unwrap_or_else(|_| {
                        panic!("GB18030 prefix scan failed at full length for {encoded:02x?}")
                    }),
                encoded.len(),
                "full-length prefix, bytes {encoded:02x?}"
            );
        }

        #[cfg(target_env = "gnu")]
        #[test]
        fn successful_transliteration_does_not_report_diagnostic_loss_after_growth() {
            let encoding = for_code_page(28591).unwrap();
            let text = format!("漢{}", "Ⅷ".repeat(80));
            let encoded = encoding.encode(&text).unwrap();
            assert!(!encoded.had_loss);
            assert_eq!(encoded.bytes.len(), 1 + 4 * 80);
            assert_eq!(
                &*encoded.bytes,
                format!("?{}", "VIII".repeat(80)).as_bytes()
            );
        }

        #[test]
        fn cp1258_retains_final_character() {
            let encoding = for_code_page(1258).unwrap();
            assert_eq!(encoding.decode(b"\xf4").unwrap(), "ô");
            assert_eq!(&*encoding.encode("ô").unwrap().bytes, b"\xf4");
        }

        #[test]
        fn cp1258_flush_grows_a_full_output_buffer_without_losing_input() {
            let encoding = for_code_page(1258).unwrap();
            let mut input = vec![b'a'; 15];
            input.push(0xf4);
            assert_eq!(
                encoding.decode(&input).unwrap(),
                format!("{}\u{f4}", "a".repeat(15))
            );
        }

        #[cfg(not(target_env = "musl"))]
        #[test]
        fn failed_transliteration_substitutes_utf16_units() {
            let text = "[漢][😀]\0Z";
            let (bytes, loss) =
                convert_all(text.as_bytes(), c"CP1252", c"UTF-8", Some(text)).unwrap();
            assert_eq!(bytes, b"[?][??]\0Z");
            assert!(loss);
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use windows::Win32::Foundation::{BOOL, GetLastError};
    use windows::Win32::Globalization::{
        CPINFO, GetACP, GetCPInfo, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar,
        WideCharToMultiByte,
    };
    use windows::core::PCSTR;

    pub(super) fn system_default() -> ClientEncoding {
        // SAFETY: GetACP takes no pointers and reads the Windows ANSI code page.
        ClientEncoding(unsafe { GetACP() })
    }

    fn native_error(operation: &str, encoding: ClientEncoding) -> ConvError {
        // SAFETY: GetLastError takes no arguments and reads thread-local state.
        let error = unsafe { GetLastError() };
        tracing::error!(
            ?error,
            code_page = encoding.0,
            operation,
            "Client encoding conversion failed"
        );
        ConvError::Internal
    }

    fn check_length(len: usize) -> Result<(), ConvError> {
        i32::try_from(len).map(|_| ()).map_err(|error| {
            tracing::error!(%error, len, "Client encoding input exceeds Windows API limit");
            ConvError::Internal
        })
    }

    pub(super) fn encode(
        encoding: ClientEncoding,
        text: &str,
    ) -> Result<(Vec<u8>, bool), ConvError> {
        let wide_len = text.encode_utf16().count();
        check_length(wide_len)?;
        let mut wide = zeroed_buffer::<u16>(wide_len)?;
        for (unit, value) in wide.iter_mut().zip(text.encode_utf16()) {
            *unit = value;
        }
        let mut used_default = BOOL::default();
        // SAFETY: The slice length fits i32. Both calls use complete UTF-16
        // input, explicit lengths (including NULs), and valid output pointers.
        let required = unsafe {
            WideCharToMultiByte(
                encoding.0,
                0,
                &wide,
                None,
                PCSTR::null(),
                Some(&mut used_default),
            )
        };
        if required <= 0 {
            return Err(native_error("WideCharToMultiByte sizing", encoding));
        }
        let mut bytes = zeroed_buffer(usize::try_from(required).map_err(|_| ConvError::Internal)?)?;
        // SAFETY: The destination is exactly the size returned by the same
        // conversion. Default best-fit behavior matches native ODBC.
        let written = unsafe {
            WideCharToMultiByte(
                encoding.0,
                0,
                &wide,
                Some(&mut bytes),
                PCSTR::null(),
                Some(&mut used_default),
            )
        };
        if written <= 0 {
            return Err(native_error("WideCharToMultiByte", encoding));
        }
        if written != required {
            tracing::error!(
                required,
                written,
                "Client encoding size changed during conversion"
            );
            return Err(ConvError::Internal);
        }
        Ok((bytes, used_default.as_bool()))
    }

    /// Encodes `units` into `out`, which must hold at least four bytes per
    /// unit, with [`encode`]'s flags and default character. Returns the bytes
    /// written and whether the default character was used.
    pub(super) fn encode_units(
        encoding: ClientEncoding,
        units: &[u16],
        out: &mut [u8],
    ) -> Result<(usize, bool), ConvError> {
        debug_assert!(out.len() >= units.len() * 4);
        if units.is_empty() {
            return Ok((0, false));
        }
        let mut used_default = BOOL::default();
        // SAFETY: both slices carry their own lengths, which fit i32, and
        // `out` has room for any ANSI code page's output for `units`.
        let written = unsafe {
            WideCharToMultiByte(
                encoding.0,
                0,
                units,
                Some(out),
                PCSTR::null(),
                Some(&mut used_default),
            )
        };
        match usize::try_from(written) {
            Ok(written) if written > 0 => Ok((written, used_default.as_bool())),
            _ => Err(native_error("WideCharToMultiByte", encoding)),
        }
    }

    /// [`encode_units`] of `ch` alone through stack buffers: the bytes it
    /// takes and whether it took the default character.
    pub(super) fn encode_char(
        encoding: ClientEncoding,
        ch: char,
    ) -> Result<(usize, bool), ConvError> {
        let mut units = [0_u16; 2];
        let mut out = [0_u8; 8];
        encode_units(encoding, ch.encode_utf16(&mut units), &mut out)
    }

    pub(super) fn decode(encoding: ClientEncoding, bytes: &[u8]) -> Result<String, ConvError> {
        check_length(bytes.len())?;
        // SAFETY: Input length fits the API's i32 parameter; a missing output
        // slice requests the exact UTF-16 size.
        let required = unsafe {
            MultiByteToWideChar(encoding.0, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None)
        };
        if required <= 0 {
            return Err(native_error("MultiByteToWideChar sizing", encoding));
        }
        let mut wide = zeroed_buffer(usize::try_from(required).map_err(|_| ConvError::Internal)?)?;
        // SAFETY: Explicit slice lengths are checked and the output is exactly
        // the size returned by the sizing call. Flags zero retain replacement.
        let written = unsafe {
            MultiByteToWideChar(
                encoding.0,
                MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
                bytes,
                Some(&mut wide),
            )
        };
        if written <= 0 {
            return Err(native_error("MultiByteToWideChar", encoding));
        }
        if written != required {
            tracing::error!(
                required,
                written,
                "Client decoding size changed during conversion"
            );
            return Err(ConvError::Internal);
        }
        String::from_utf16(&wide).map_err(|error| {
            tracing::error!(%error, code_page = encoding.0, "Windows returned invalid UTF-16");
            ConvError::InvalidCharacterValue
        })
    }

    pub(super) fn prefix_len(
        encoding: ClientEncoding,
        bytes: &[u8],
        capacity: usize,
    ) -> Result<usize, ConvError> {
        let mut info = CPINFO::default();
        // SAFETY: info is a writable, correctly aligned CPINFO.
        unsafe { GetCPInfo(encoding.0, &mut info) }.map_err(|error| {
            tracing::error!(%error, code_page = encoding.0, "GetCPInfo failed");
            ConvError::Internal
        })?;
        if info.MaxCharSize == 1 {
            return Ok(capacity);
        }
        if info.MaxCharSize != 2 {
            tracing::error!(
                code_page = encoding.0,
                "Unsupported ANSI code page character width"
            );
            return Err(ConvError::Internal);
        }
        let mut end = 0;
        while end < capacity {
            let byte = *bytes.get(end).ok_or(ConvError::Internal)?;
            let is_lead = info
                .LeadByte
                .as_chunks::<2>()
                .0
                .iter()
                .any(|&[start, stop]| start != 0 && (start..=stop).contains(&byte));
            let width = if is_lead { 2 } else { 1 };
            if width > capacity - end {
                break;
            }
            end += width;
        }
        Ok(end)
    }

    #[cfg(any(test, feature = "e2e-test-client-code-page"))]
    pub(super) fn for_code_page(code_page: u32) -> Option<ClientEncoding> {
        if code_page == 65001 {
            return Some(ClientEncoding::UTF8);
        }
        if !matches!(
            code_page,
            437 | 850 | 874 | 932 | 936 | 949 | 950 | 1250..=1258 | 1361
        ) {
            return None;
        }
        let mut info = CPINFO::default();
        // SAFETY: info is a writable CPINFO.
        unsafe { GetCPInfo(code_page, &mut info) }.ok()?;
        Some(ClientEncoding(code_page))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn native_conversion_failures_preserve_internal_error_diagnostics() {
            let encoding = ClientEncoding(u32::MAX);
            assert_eq!(encoding.encode("é").unwrap_err(), ConvError::Internal);
            assert_eq!(encoding.decode(b"\xe9").unwrap_err(), ConvError::Internal);
            assert_eq!(
                encoding.prefix_len(b"\xe9", 1).unwrap_err(),
                ConvError::Internal
            );
            assert_eq!(
                encoding.utf8_offset_for_client_bytes("é", 1).unwrap_err(),
                ConvError::Internal
            );
        }

        #[test]
        fn windows_length_limit_is_checked_without_allocating() {
            let max_length = usize::try_from(i32::MAX).unwrap();
            assert!(check_length(max_length).is_ok());
            assert_eq!(
                check_length(max_length + 1).unwrap_err(),
                ConvError::Internal
            );
        }

        #[test]
        fn utf8_native_boundary_scan_rejects_unsupported_character_width() {
            assert_eq!(
                prefix_len(ClientEncoding::UTF8, "é".as_bytes(), 1).unwrap_err(),
                ConvError::Internal
            );
        }
    }
}
