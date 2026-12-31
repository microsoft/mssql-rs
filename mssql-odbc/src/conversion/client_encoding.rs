// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Connection-local encoding of application `SQL_C_CHAR` values, independent of
//! the server collation. Inputs are complete Unicode text chunks; this codec
//! does not retain streaming state or alter the process locale.

use std::borrow::Cow;

use super::error::ConvError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClientEncoding(u32);

#[cfg(any(test, feature = "e2e-test-client-code-page"))]
const E2E_TEST_CLIENT_CODE_PAGE: &str = "MSSQL_ODBC_TEST_CLIENT_CODE_PAGE";

#[derive(Debug)]
pub(crate) struct ClientEncoded<'a> {
    pub(crate) bytes: Cow<'a, [u8]>,
    pub(crate) had_loss: bool,
}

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

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_strict_legacy_decode_recovers_reported_invalid_sequences() {
        let encoding = ClientEncoding::for_code_page(932).unwrap();
        // An invalid DBCS lead byte takes the byte after it along, unless that
        // byte is NUL or there is none (MultiByteToWideChar, `SkipDoubleCh`).
        for (bytes, expected) in [
            (&b"a\x82 b"[..], "a\u{30fb}b"),
            (&b"\x82\0"[..], "\u{30fb}\0"),
            (&b"\x82"[..], "\u{30fb}"),
        ] {
            assert_eq!(encoding.decode_lossy(bytes).unwrap(), expected);
        }
        assert_eq!(
            encoding.decode_lossy(&b"\x82 ".repeat(32)).unwrap(),
            "\u{30fb}".repeat(32)
        );
    }

    /// AB#52278: every byte glibc 2.35 rejects without consuming it, which is
    /// not a DBCS lead byte, is replaced on its own, so the character after it
    /// survives. msodbcsql's `Globalization.h` skipped the next byte too until
    /// its PR 9227. glibc defines every byte of CP437, CP850 and CP1256.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn an_invalid_single_byte_keeps_the_character_after_it() {
        for (code_page, invalid, replacement) in [
            (932, 0x80, '\u{30fb}'),
            (932, 0xa0, '\u{30fb}'),
            (932, 0xfd, '\u{30fb}'),
            (936, 0xff, '?'),
            (949, 0x80, '?'),
            (949, 0xff, '?'),
            (950, 0xff, '?'),
            (874, 0xdb, '?'),
            (1250, 0x81, '?'),
            (1251, 0x98, '?'),
            (1252, 0x81, '?'),
            (1253, 0xd2, '?'),
            (1254, 0x81, '?'),
            (1255, 0xd9, '?'),
            (1257, 0x81, '?'),
            (1258, 0x81, '?'),
        ] {
            let encoding = ClientEncoding::for_code_page(code_page).unwrap();
            let mut input = b"{\"k\":\"".to_vec();
            input.extend([invalid, b'x', b'"', b'}']);
            assert_eq!(
                encoding.decode_lossy(&input).unwrap(),
                format!("{{\"k\":\"{replacement}x\"}}"),
                "code page {code_page}, byte {invalid:#04x}"
            );
            assert_eq!(
                encoding.decode_lossy(&[invalid, b' ']).unwrap(),
                format!("{replacement} "),
                "code page {code_page}, byte {invalid:#04x} before a space"
            );
        }
    }

    /// glibc's CP1255 and CP1258 decoders hold back a base character that a
    /// following mark could combine with. msodbcsql's `EncodingConverter::Convert`
    /// writes the default character before its end-of-loop flush emits that
    /// character, so the replacement comes first; this driver keeps the order.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_held_back_base_character_follows_the_replacement() {
        for (code_page, input, expected) in [
            (1258, &b"a\x81x"[..], "?ax"),
            (1258, &b"a\x81"[..], "?a"),
            (1255, &b"\xe0\xd9x"[..], "?\u{05d0}x"),
            (1258, &b"\"\x81x"[..], "\"?x"),
        ] {
            let encoding = ClientEncoding::for_code_page(code_page).unwrap();
            assert_eq!(
                encoding.decode_lossy(input).unwrap(),
                expected,
                "code page {code_page}, input {input:02x?}"
            );
        }
    }

    /// GB18030 keeps the pair skip, as msodbcsql does for its bcp buffer cut.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn gb18030_still_skips_the_byte_after_an_invalid_one() {
        let encoding = ClientEncoding::for_code_page(54936).unwrap();
        assert_eq!(encoding.decode_lossy(b"a\xffxb").unwrap(), "a?b");
    }

    /// glibc bug 35016: CP949 consumes the undefined pair `A2 E8` before it
    /// reports `EILSEQ`. Nothing more is skipped, in the middle of a value or at
    /// its end. The strict decoder says independently what this glibc makes of
    /// the pair: a fixed glibc maps it to a character, and the lossy result
    /// must then carry that character where it would otherwise carry `?`.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_cp949_pair_iconv_already_consumed_is_not_skipped_again() {
        let encoding = ClientEncoding::for_code_page(949).unwrap();
        let pair = match encoding.decode(b"\xa2\xe8") {
            Ok(text) => {
                assert_eq!(text.chars().count(), 1, "the pair is one character");
                text.into_owned()
            }
            Err(error) => {
                assert_eq!(error, ConvError::InvalidCharacterValue);
                "?".to_owned()
            }
        };
        for (bytes, expected) in [
            (
                &b"{\"k\":\"\xa2\xe8x\"}"[..],
                format!("{{\"k\":\"{pair}x\"}}"),
            ),
            (&b"a\xa2\xe8"[..], format!("a{pair}")),
            (&b"\xa2\xe8\xa2\xe8b"[..], format!("{pair}{pair}b")),
        ] {
            assert_eq!(
                encoding.decode_lossy(bytes).unwrap(),
                expected,
                "bytes {bytes:02x?}"
            );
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

    /// Non-strict client-to-Unicode conversion used by ordinary TVP text.
    pub(crate) fn decode_lossy(self, bytes: &[u8]) -> Result<Cow<'_, str>, ConvError> {
        if self.is_utf8() {
            return Ok(String::from_utf8_lossy(bytes));
        }
        if self.is_ascii_compatible() && bytes.is_ascii() {
            return self.decode(bytes);
        }
        #[cfg(test)]
        test_support::check(test_support::Call::Decode)?;
        #[cfg(unix)]
        let decoded = platform::decode_lossy(self, bytes);
        #[cfg(windows)]
        let decoded = platform::decode(self, bytes);
        decoded.map(Cow::Owned)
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
            let mut utf8 = [0; 4];
            let encoded = self.encode(character.encode_utf8(&mut utf8))?;
            encoded_bytes = encoded_bytes.saturating_add(encoded.bytes.len());
            if encoded_bytes >= byte_offset {
                return Ok(source_offset + character.len_utf8());
            }
        }
        Ok(text.len())
    }

    /// Encoded-character boundary checks and bound-column truncation.
    /// Resumable SQLGetData byte offsets need not fall on character boundaries.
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

    #[cfg(any(test, feature = "e2e-test-client-code-page"))]
    pub(crate) fn for_code_page(code_page: u32) -> Option<Self> {
        platform::for_code_page(code_page)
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
        Decode,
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

    /// `Globalization.h::DefaultWChar`: the legacy code-page default.
    fn default_char(encoding: ClientEncoding) -> char {
        if encoding.0 == 932 { '\u{30fb}' } else { '?' }
    }

    /// `IsDBCSLeadByteEx` (msodbcsql xplat `StringFunctions.cpp`).
    fn is_dbcs_lead_byte(code_page: u32, byte: u8) -> bool {
        match code_page {
            932 => matches!(byte, 0x81..=0x9f | 0xe0..=0xfc),
            936 | 949 | 950 => matches!(byte, 0x81..=0xfe),
            _ => false,
        }
    }

    /// Bytes to skip after iconv reports `EILSEQ`, having read `consumed` in
    /// that call and left `rest`. As msodbcsql's `EncodingConverter::Convert`
    /// does since its PR 9227, and as `MultiByteToWideChar` does, an invalid
    /// DBCS lead byte takes the byte after it along and any other invalid byte
    /// stands alone, so it cannot swallow the valid character that follows.
    fn invalid_sequence_len(encoding: ClientEncoding, consumed: &[u8], rest: &[u8]) -> usize {
        // iconv already read the invalid sequence: none is left, or glibc bug
        // 35016, which reports CP949 `A2 E8` only after consuming it.
        if rest.is_empty() || (encoding.0 == 949 && consumed.ends_with(&[0xa2, 0xe8])) {
            return 0;
        }
        // GB18030 keeps the pair skip that msodbcsql's bcp buffer cut assumes.
        let pair = encoding.0 == 54936 || is_dbcs_lead_byte(encoding.0, rest[0]);
        if pair && rest.get(1).is_some_and(|&byte| byte != 0) {
            2
        } else {
            1
        }
    }

    fn convert_all(
        input: &[u8],
        to: &CStr,
        from: &CStr,
        source_text: Option<&str>,
        lossy_source: Option<ClientEncoding>,
    ) -> Result<(Vec<u8>, bool), ConvError> {
        let mut size = input.len().max(16);
        'retry: loop {
            let mut output = zeroed_buffer(size)?;
            let mut converter = Converter::open(to, from)?;
            let mut read = 0;
            let mut written = 0;
            let mut loss = false;
            loop {
                let remaining = input.get(read..).ok_or(ConvError::Internal)?;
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
                        loss = true;
                        tracing::trace!(%error, ?to, offset = read, "Substituting unrepresentable client character");
                        continue;
                    }
                    if let Some(source) = lossy_source
                        && matches!(error.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL))
                    {
                        let mut utf8 = [0; 4];
                        let replacement = default_char(source).encode_utf8(&mut utf8).as_bytes();
                        if output.len() - written < replacement.len() {
                            size = size.checked_mul(2).ok_or(ConvError::Internal)?;
                            continue 'retry;
                        }
                        output[written..written + replacement.len()].copy_from_slice(replacement);
                        written += replacement.len();
                        read += if error.raw_os_error() == Some(libc::EILSEQ) {
                            let (consumed, rest) = remaining
                                .split_at_checked(converted.read)
                                .ok_or(ConvError::Internal)?;
                            invalid_sequence_len(source, consumed, rest)
                        } else {
                            1
                        };
                        loss = true;
                        tracing::trace!(%error, ?from, offset = read, "Substituting invalid client character");
                        continue;
                    }
                    tracing::error!(%error, ?to, ?from, offset = read, "iconv failed");
                    return Err(match error.raw_os_error() {
                        Some(libc::EILSEQ | libc::EINVAL) => ConvError::InvalidCharacterValue,
                        _ => ConvError::Internal,
                    });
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
            None,
        )
    }

    pub(super) fn decode(encoding: ClientEncoding, bytes: &[u8]) -> Result<String, ConvError> {
        let (converted, _) = convert_all(bytes, c"UTF-8", charset(encoding, false)?, None, None)?;
        String::from_utf8(converted).map_err(|error| {
            tracing::error!(%error, code_page = encoding.0, "iconv returned invalid UTF-8");
            ConvError::InvalidCharacterValue
        })
    }

    pub(super) fn decode_lossy(
        encoding: ClientEncoding,
        bytes: &[u8],
    ) -> Result<String, ConvError> {
        let (converted, _) = convert_all(
            bytes,
            c"UTF-8",
            charset(encoding, false)?,
            None,
            Some(encoding),
        )?;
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
        fn dbcs_lead_bytes_match_is_dbcs_lead_byte_ex() {
            for (code_page, leads) in [
                (932, &[0x81, 0x9f, 0xe0, 0xfc][..]),
                (936, &[0x81, 0xfe][..]),
                (949, &[0x81, 0xfe][..]),
                (950, &[0x81, 0xfe][..]),
            ] {
                for &byte in leads {
                    assert!(
                        is_dbcs_lead_byte(code_page, byte),
                        "{code_page} {byte:#04x}"
                    );
                }
            }
            for (code_page, others) in [
                (932, &[0x00, 0x41, 0x80, 0xa0, 0xdf, 0xfd, 0xff][..]),
                (936, &[0x41, 0x80, 0xff][..]),
                (949, &[0x41, 0x80, 0xff][..]),
                (950, &[0x41, 0x80, 0xff][..]),
                (1253, &[0x81, 0xd2, 0xfe][..]),
                (54936, &[0x81, 0xfe][..]),
            ] {
                for &byte in others {
                    assert!(
                        !is_dbcs_lead_byte(code_page, byte),
                        "{code_page} {byte:#04x}"
                    );
                }
            }
        }

        #[test]
        fn invalid_sequence_len_follows_globalization_convert() {
            let cases: [(u32, &[u8], &[u8], usize); 10] = [
                (1253, b"", b"\xd2x", 1),
                (932, b"", b"\x80x", 1),
                (932, b"", b"\x82x", 2),
                (932, b"", b"\x82\0", 1),
                (932, b"", b"\x82", 1),
                (54936, b"", b"\xffx", 2),
                (949, b"\xa2\xe8", b"x", 0),
                (949, b"a\xa2\xe8", b"", 0),
                (936, b"\xa2\xe8", b"x", 1),
                (1253, b"ab", b"", 0),
            ];
            for (code_page, consumed, rest, expected) in cases {
                assert_eq!(
                    invalid_sequence_len(ClientEncoding(code_page), consumed, rest),
                    expected,
                    "{code_page} {consumed:02x?} {rest:02x?}"
                );
            }
        }

        #[test]
        fn non_strict_legacy_decode_respects_the_system_error_contract() {
            let input = b"a\x82 b";
            let mut converter = Converter::open(c"UTF-8", c"CP932").unwrap();
            let mut output = [0; 32];
            // Probe the OS primitive, not decode_lossy's recovery logic.
            // Globalization.h::Convert preserves successful iconv output.
            let converted = converter.convert(Some(input), &mut output);
            let expected = match converted.error {
                None => {
                    assert_eq!(converted.read, input.len());
                    assert_eq!(&output[..converted.written], b"ab");
                    "ab"
                }
                Some(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::EILSEQ));
                    assert_eq!(converted.read, 1);
                    assert_eq!(&output[..converted.written], b"a");
                    "a\u{30fb}b"
                }
            };
            assert_eq!(ClientEncoding(932).decode_lossy(input).unwrap(), expected);
        }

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
                    convert_all(b"A", to, from, None, None).unwrap_err(),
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
                convert_all(text.as_bytes(), c"CP1252", c"UTF-8", Some(text), None).unwrap();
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
