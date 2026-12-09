// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fmt::Write as _;

#[cfg(any(test, fuzzing))]
use crate::api::escape::CodeScan;
use crate::api::odbc_types::{
    SQL_NTS, SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SqlInteger, SqlReturn, SqlSmallInt, SqlWChar,
};
use crate::api::sqlstate::{WARN_STRING_TRUNCATION, post_diag};
use crate::error::HasDiagnostics;
use mssql_tds::datatypes::sql_string::{EncodingType, ResolvedDecoder, ResolvedEncoding};
use mssql_tds::encoding_rs::{CoderResult, Decoder, WINDOWS_1252};

const CP1252_SCRATCH_UNITS: usize = 256;
const DECODE_SCRATCH_UNITS: usize = 256;
const UTF16_READ_CHUNK_UNITS: usize = 64;

/// Resolve only when delivery can proceed: unknown LCIDs use the shared
/// resolver's CP1252 fallback and warning, without a second generic decode.
pub(crate) fn is_cp1252(encoding: &EncodingType) -> bool {
    encoding.encoding() == Some(WINDOWS_1252)
}

/// CP1252 has exactly one UTF-16 unit per byte, so only the delivered prefix
/// needs decoding. Scratch space is bounded independently of the value size.
///
/// # Safety
/// Same destination and non-overlap contract as [`copy_with_nul`], in UTF-16 units.
pub(crate) unsafe fn copy_cp1252_with_nul(
    dst: *mut SqlWChar,
    buf_len: usize,
    bytes: &[u8],
) -> bool {
    if dst.is_null() {
        return false;
    }
    if buf_len == 0 {
        return !bytes.is_empty();
    }
    let copied = bytes.len().min(buf_len - 1);
    let mut scratch = [0_u16; CP1252_SCRATCH_UNITS];
    let mut decoder = WINDOWS_1252.new_decoder_without_bom_handling();
    for (index, chunk) in bytes[..copied].chunks(scratch.len()).enumerate() {
        let (result, read, written, errors) = decoder.decode_to_utf16(chunk, &mut scratch, false);
        debug_assert_eq!(result, CoderResult::InputEmpty);
        debug_assert_eq!((read, written, errors), (chunk.len(), chunk.len(), false));
        // SAFETY: CP1252 writes one unit per byte. Byte copying permits an
        // unaligned application pointer; the prefix leaves room for the NUL.
        unsafe {
            std::ptr::copy_nonoverlapping(
                scratch.as_ptr().cast::<u8>(),
                dst.add(index * scratch.len()).cast::<u8>(),
                written * size_of::<SqlWChar>(),
            );
        }
    }
    unsafe { dst.add(copied).write_unaligned(0) };
    copied < bytes.len()
}

/// A streaming decoder for a string's wire encoding that, unlike
/// [`ResolvedEncoding::try_new_decoder_without_bom_handling`], keeps the
/// `encoding_rs` state on the stack. The OEM tables carry no state to box.
pub(crate) enum StackDecoder {
    EncodingRs(Decoder),
    Oem(ResolvedDecoder),
}

impl StackDecoder {
    pub(crate) fn new(encoding: ResolvedEncoding) -> Option<Self> {
        match encoding.as_encoding_rs() {
            Some(encoding) => Some(Self::EncodingRs(
                encoding.new_decoder_without_bom_handling(),
            )),
            None => encoding
                .try_new_decoder_without_bom_handling()
                .map(Self::Oem),
        }
    }
}

/// A unit of decoded text: a UTF-8 byte or a UTF-16 code unit.
pub(crate) trait DecodedUnit: Copy + Default {
    /// Decodes `src` as the end of the input, with `encoding_rs`'s result
    /// convention.
    fn decode_last(
        decoder: &mut StackDecoder,
        src: &[u8],
        dst: &mut [Self],
    ) -> (CoderResult, usize, usize, bool);
}

impl DecodedUnit for u8 {
    fn decode_last(
        decoder: &mut StackDecoder,
        src: &[u8],
        dst: &mut [u8],
    ) -> (CoderResult, usize, usize, bool) {
        match decoder {
            StackDecoder::EncodingRs(decoder) => decoder.decode_to_utf8(src, dst, true),
            StackDecoder::Oem(decoder) => decoder.decode_to_utf8(src, dst, true),
        }
    }
}

impl DecodedUnit for u16 {
    fn decode_last(
        decoder: &mut StackDecoder,
        src: &[u8],
        dst: &mut [u16],
    ) -> (CoderResult, usize, usize, bool) {
        match decoder {
            StackDecoder::EncodingRs(decoder) => decoder.decode_to_utf16(src, dst, true),
            StackDecoder::Oem(decoder) => decoder.decode_to_utf16(src, dst, true),
        }
    }
}

/// Decodes all of `bytes` and copies the decoded UTF-8 bytes or UTF-16 units
/// from the `skip`-th on into a caller buffer of `buf_len` elements, leaving
/// what decoding them to a `String` and copying that from the same offset
/// with [`copy_with_nul`] or [`copy_utf16_from_with_nul`] would: malformed
/// input replaced, the window that fits, and a NUL. The text passes through a
/// stack buffer instead. Returns how many units follow `skip`, whether they
/// were truncated, and whether the input was malformed.
///
/// # Safety
/// - `dst`, if non-null, must be writable for `buf_len` elements of `T`.
/// - `dst` and `bytes` must not overlap.
pub(crate) unsafe fn decode_with_nul<T: DecodedUnit>(
    dst: *mut T,
    buf_len: usize,
    mut bytes: &[u8],
    decoder: &mut StackDecoder,
    skip: usize,
) -> (usize, bool, bool) {
    let payload = buf_len.saturating_sub(1);
    let end = skip.saturating_add(payload);
    let mut scratch = [T::default(); DECODE_SCRATCH_UNITS];
    let (mut decoded, mut malformed) = (0_usize, false);
    loop {
        let (result, read, written, errors) = T::decode_last(decoder, bytes, &mut scratch);
        malformed |= errors;
        let from = decoded.max(skip);
        let to = (decoded + written).min(end);
        if from < to && !dst.is_null() {
            // SAFETY: `skip <= from < to <= skip + payload` and `payload <
            // buf_len`, so the copy lands inside the caller's buffer. Byte
            // copying permits an unaligned pointer.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    scratch.as_ptr().add(from - decoded).cast::<u8>(),
                    dst.add(from - skip).cast::<u8>(),
                    (to - from) * size_of::<T>(),
                );
            }
        }
        decoded += written;
        bytes = &bytes[read..];
        if result == CoderResult::InputEmpty {
            break;
        }
    }
    let remaining = decoded.saturating_sub(skip);
    if dst.is_null() {
        return (remaining, false, malformed);
    }
    if buf_len == 0 {
        return (remaining, remaining != 0, malformed);
    }
    // SAFETY: `min(remaining, payload) < buf_len`.
    unsafe {
        dst.add(remaining.min(payload))
            .write_unaligned(T::default())
    };
    (remaining, remaining > payload, malformed)
}

/// Bit 0 of the COLMETADATA flags word marks a column nullable (`fNullable`).
/// Shared by any RPC-backed result set (`SQLGetTypeInfo`, catalog functions)
/// that clears it on the ODBC-mandated NOT NULL columns after execution.
pub(crate) const COLMETA_NULLABLE_FLAG: u16 = 0x01;

const UTF16_HIGH_SURROGATE_START: u16 = 0xD800;
const UTF16_HIGH_SURROGATE_END: u16 = 0xDBFF;
const UTF16_LOW_SURROGATE_START: u16 = 0xDC00;
const UTF16_LOW_SURROGATE_END: u16 = 0xDFFF;

#[inline]
pub(crate) fn is_high_surrogate(unit: u16) -> bool {
    (UTF16_HIGH_SURROGATE_START..=UTF16_HIGH_SURROGATE_END).contains(&unit)
}

#[inline]
fn is_low_surrogate(unit: u16) -> bool {
    (UTF16_LOW_SURROGATE_START..=UTF16_LOW_SURROGATE_END).contains(&unit)
}

#[inline]
pub(crate) fn is_surrogate_pair(high: u16, low: u16) -> bool {
    is_high_surrogate(high) && is_low_surrogate(low)
}

/// Write `value` to `ptr` if non-null. Every ODBC out-parameter pointer may
/// legitimately be null (caller opting out of that value), so the
/// `if (p) *p = v;` idiom appears at almost every entry point. Centralizing
/// it keeps individual call sites clean and puts a single chokepoint to audit
/// when reviewing pointer writes.
///
/// The write is unaligned. These are application pointers, and
/// `SQL_ATTR_ROW_BIND_OFFSET_PTR` displaces some of them by an arbitrary byte
/// count, so alignment cannot be assumed — and unlike C, where a misaligned
/// store is merely slow on x86, an aligned `write` to a misaligned address is UB
/// in Rust on every target.
///
/// # Safety
/// `ptr`, if non-null, must be valid for writing one `T`.
pub(crate) unsafe fn write_if_some<T: Copy>(ptr: *mut T, value: T) {
    if !ptr.is_null() {
        unsafe { ptr.write_unaligned(value) };
    }
}

/// Copies complete UTF-16LE code units without decoding or replacing surrogates.
/// Capacity and truncation follow [`copy_with_nul`], in `SqlWChar` units.
///
/// # Safety
/// - `dst`, if non-null, must be writable for `buf_len` `SqlWChar`s.
/// - `dst` and `bytes` must not overlap.
/// - `bytes` must contain an even number of bytes.
pub(crate) unsafe fn copy_utf16le_with_nul(
    dst: *mut SqlWChar,
    buf_len: usize,
    bytes: &[u8],
) -> bool {
    debug_assert!(bytes.len().is_multiple_of(2));
    if dst.is_null() {
        return false;
    }
    if buf_len == 0 {
        return !bytes.is_empty();
    }
    let units = bytes.len() / 2;
    let copied = units.min(buf_len - 1);
    for (index, unit) in bytes.as_chunks::<2>().0.iter().take(copied).enumerate() {
        // SAFETY: index and the terminator are within the caller's capacity;
        // application buffers need not be aligned.
        unsafe { dst.add(index).write_unaligned(u16::from_le_bytes(*unit)) };
    }
    unsafe { dst.add(copied).write_unaligned(0) };
    copied < units
}

/// Narrows ASCII-only UTF-16LE code units into bytes, one per unit. Capacity
/// and truncation follow [`copy_with_nul`], in bytes.
///
/// # Safety
/// - `dst`, if non-null, must be writable for `buf_len` bytes.
/// - `dst` and `bytes` must not overlap.
/// - `bytes` must hold whole UTF-16LE units, each an ASCII code point.
pub(crate) unsafe fn copy_narrowed_utf16le_with_nul(
    dst: *mut u8,
    buf_len: usize,
    bytes: &[u8],
) -> bool {
    debug_assert!(bytes.len().is_multiple_of(2));
    if dst.is_null() {
        return false;
    }
    let units = bytes.len() / 2;
    if buf_len == 0 {
        return units != 0;
    }
    let copied = units.min(buf_len - 1);
    for (index, &[low, _]) in bytes.as_chunks::<2>().0.iter().take(copied).enumerate() {
        // SAFETY: `index < copied <= buf_len - 1` and `dst` is writable for
        // `buf_len` bytes.
        unsafe { dst.add(index).write(low) };
    }
    // SAFETY: as above; the terminator lands within the buffer even when the
    // text was truncated.
    unsafe { dst.add(copied).write(0) };
    copied < units
}

/// Copies `src` into a caller buffer, NUL-terminating within the buffer.
/// Returns `true` if `src` was truncated (i.e., did not fit including the NUL
/// terminator). A null `dst` reports no truncation - callers use it to query
/// the required length without copying.
///
/// Generic over the element type, so the same routine handles both narrow
/// (`u8`) ODBC strings (`SQL_C_CHAR`) and wide (`u16`) ones (`SQL_C_WCHAR`).
/// `buf_len` and `src.len()` are both element counts of `T`, not byte counts -
/// callers passing a byte length for `T = u16` must divide by `size_of::<u16>()`
/// first.
///
/// Mirrors msodbcsql's `StringCchCopyN(dst, cchBuf, src, cchSrc)` semantics:
/// at most `buf_len - 1` source elements are copied, followed by a single NUL
/// (`T::default()`). If `buf_len == 0`, nothing is written and truncation is
/// reported when `src` is non-empty.
///
/// # Safety
/// - `dst`, if non-null, must be writable for `buf_len` `T`s.
/// - `dst` and `src` must not overlap.
///
/// Alignment of `dst` is not required: a bound `SQL_C_WCHAR` buffer can be
/// displaced by an arbitrary `SQL_ATTR_ROW_BIND_OFFSET_PTR` byte count, so the
/// copy goes through bytes and the terminator is written unaligned.
pub(crate) unsafe fn copy_with_nul<T: Copy + Default>(
    dst: *mut T,
    buf_len: usize,
    src: &[T],
) -> bool {
    if dst.is_null() {
        return false;
    }
    if buf_len == 0 {
        return !src.is_empty();
    }
    let copy_len = src.len().min(buf_len - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(
            src.as_ptr().cast::<u8>(),
            dst.cast::<u8>(),
            copy_len * std::mem::size_of::<T>(),
        );
        dst.add(copy_len).write_unaligned(T::default());
    }
    copy_len < src.len()
}

/// UTF-16 variant of [`copy_with_nul`] that encodes directly into the caller's
/// buffer instead of allocating an intermediate `Vec`.
///
/// # Safety
/// - `dst`, if non-null, must be writable for `buf_len` `SqlWChar`s.
pub(crate) unsafe fn copy_utf16_with_nul(dst: *mut SqlWChar, buf_len: usize, src: &str) -> bool {
    unsafe { copy_utf16_from_with_nul(dst, buf_len, src, 0) }
}

/// [`copy_utf16_with_nul`] from the `skip`-th UTF-16 unit of `src`, so a
/// chunked read resumes mid-text without collecting the text into a `Vec`.
///
/// # Safety
/// - `dst`, if non-null, must be writable for `buf_len` `SqlWChar`s.
pub(crate) unsafe fn copy_utf16_from_with_nul(
    dst: *mut SqlWChar,
    buf_len: usize,
    src: &str,
    skip: usize,
) -> bool {
    if dst.is_null() {
        return false;
    }

    let src_len = utf16_len(src).saturating_sub(skip);
    if buf_len == 0 {
        return src_len != 0;
    }

    let copy_len = src_len.min(buf_len - 1);
    for (index, unit) in src.encode_utf16().skip(skip).take(copy_len).enumerate() {
        // SAFETY: `dst` is non-null and writable for `buf_len` units per the
        // contract, and `index < copy_len <= buf_len - 1`.
        unsafe { dst.add(index).write_unaligned(unit) };
    }
    // SAFETY: same contract; `copy_len <= buf_len - 1`, so the terminator lands
    // within the buffer even when the value was truncated.
    unsafe { dst.add(copy_len).write_unaligned(0) };
    copy_len < src_len
}

/// Length of `text` in UTF-16 code units.
pub(crate) fn utf16_len(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    }
}

/// Bytes a [`StackText`] holds: room for any `decimal`, `money`, GUID,
/// date/time or integer text, and for every `float` short of a huge exponent.
pub(crate) const STACK_TEXT_CAPACITY: usize = 64;

/// A [`std::fmt::Write`] sink on the stack, for the character forms that are
/// short enough to render without a heap allocation. A write past its capacity
/// fails, so text that does not fit is never silently cut: the caller renders
/// it through a `String` instead.
pub(crate) struct StackText {
    buf: [u8; STACK_TEXT_CAPACITY],
    len: usize,
}

impl StackText {
    pub(crate) fn new() -> Self {
        Self {
            buf: [0; STACK_TEXT_CAPACITY],
            len: 0,
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        let bytes = self.buf.get(..self.len).unwrap_or_default();
        debug_assert!(std::str::from_utf8(bytes).is_ok());
        // SAFETY: `buf[..len]` is valid UTF-8: `write_str` only appends whole
        // `&str`s, and `strip_sub_one_leading_zero` only removes the ASCII `0`
        // of a leading `0.` or `-0.`, which cannot split a multi-byte sequence.
        // Validating it again cost a bound fetch of `decimal` text about 2% of
        // its instructions.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }

    /// Removes the zero before the decimal point of a value below one, as
    /// [`split_sub_one_leading_zero`](crate::api::get_data::split_sub_one_leading_zero)
    /// describes: `0.5000` becomes `.5000`, `-0.0001` becomes `-.0001`.
    pub(crate) fn strip_sub_one_leading_zero(&mut self) {
        let text = self.buf.get(..self.len).unwrap_or_default();
        let (prefix, _) = crate::api::get_data::split_sub_one_leading_zero(text);
        // The prefix is `.` or `-.`; the zero it replaces sits just before the point.
        if let Some(zero) = prefix.len().checked_sub(1) {
            self.buf.copy_within(zero + 1..self.len, zero);
            self.len -= 1;
        }
    }
}

impl std::fmt::Write for StackText {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self
            .len
            .checked_add(s.len())
            .filter(|&end| end <= STACK_TEXT_CAPACITY)
            .ok_or(std::fmt::Error)?;
        self.buf
            .get_mut(self.len..end)
            .ok_or(std::fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Read a UTF-16 string from a raw pointer and an explicit or NUL-terminated length.
///
/// # Safety
/// - `ptr` must be readable for `length` `SQLWCHAR`s, or for all characters up to
///   and including the first NUL terminator when `length == SQL_NTS`.
pub(crate) unsafe fn read_utf16(ptr: *const SqlWChar, length: SqlSmallInt) -> String {
    unsafe { read_utf16_long(ptr, SqlInteger::from(length)) }
}

/// [`read_utf16`] for entry points whose length argument is a `SQLINTEGER`
/// rather than a `SQLSMALLINT`.
///
/// A length of zero reads nothing, so the pointer is never dereferenced — an
/// application is entitled to pair a zero length with a placeholder pointer,
/// and msodbcsql accepts that combination. A null pointer is likewise treated
/// as an empty value rather than faulting: this is an FFI boundary, and a
/// driver that aborts takes its host process down with it.
///
/// # Safety
/// - `ptr` must be readable for `length` `SQLWCHAR`s, or up to and including the
///   first NUL terminator when `length == SQL_NTS`.
/// - `length` must be non-negative or exactly `SQL_NTS`; callers validate that
///   first and report `HY090` otherwise.
/// - The input need not be aligned for `SQLWCHAR`.
pub(crate) unsafe fn read_utf16_long(ptr: *const SqlWChar, length: SqlInteger) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let len = if length == SqlInteger::from(SQL_NTS) {
        let mut len = 0usize;
        // SAFETY: the caller provides readable units through the terminator;
        // application buffers need not be aligned.
        while unsafe { ptr.add(len).read_unaligned() } != 0 {
            len += 1;
        }
        len
    } else {
        match usize::try_from(length) {
            Ok(0) | Err(_) => return String::new(),
            Ok(len) => len,
        }
    };

    // Statement text is mostly ASCII, so whole chunks are narrowed at once and
    // only chunks holding a non-ASCII unit are decoded scalar by scalar.
    let mut text = String::with_capacity(len);
    let mut chunk = [0_u16; UTF16_READ_CHUNK_UNITS];
    let mut ascii = [0_u8; UTF16_READ_CHUNK_UNITS];
    let mut start = 0;
    while start < len {
        let count = (len - start).min(UTF16_READ_CHUNK_UNITS);
        // SAFETY: `start + count <= len` stays within the caller's readable
        // extent. Copying bytes into the aligned stack buffer permits an
        // unaligned source without forming a slice over application memory.
        unsafe {
            std::ptr::copy_nonoverlapping(
                ptr.add(start).cast::<u8>(),
                chunk.as_mut_ptr().cast::<u8>(),
                count * size_of::<SqlWChar>(),
            );
        }
        let units = chunk.get(..count).unwrap_or_default();
        // ORing every unit together leaves a bit at or above 0x80 set iff some
        // unit is non-ASCII. Unlike `all(|u| u < 0x80)` it never exits early,
        // so the compiler can vectorize it.
        if units.iter().fold(0, |any, &unit| any | unit) < 0x80 {
            for (byte, &unit) in ascii.iter_mut().zip(units) {
                [*byte, _] = unit.to_le_bytes();
            }
            // Every byte is below 0x80, so the conversion cannot fail.
            let narrowed = ascii.get(..count).unwrap_or_default();
            text.push_str(std::str::from_utf8(narrowed).unwrap_or_default());
            start += count;
            continue;
        }
        // A high surrogate ending a chunk is left for the next one, so a pair
        // straddling the edge decodes whole. Only a full chunk can be followed
        // by more input, so the decoded prefix is never empty.
        let decoded = match units.split_last() {
            Some((&last, head)) if is_high_surrogate(last) && start + count < len => head,
            _ => units,
        };
        text.extend(
            char::decode_utf16(decoded.iter().copied())
                .map(|scalar| scalar.unwrap_or(char::REPLACEMENT_CHARACTER)),
        );
        start += decoded.len();
    }
    text
}

/// The per-scalar decoder [`read_utf16_long`] replaced, kept as its
/// differential oracle.
///
/// # Safety
/// Same contract as [`read_utf16_long`].
#[cfg(test)]
unsafe fn read_utf16_long_reference(ptr: *const SqlWChar, length: SqlInteger) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let len = if length == SqlInteger::from(SQL_NTS) {
        let mut len = 0usize;
        while unsafe { ptr.add(len).read_unaligned() } != 0 {
            len += 1;
        }
        len
    } else {
        match usize::try_from(length) {
            Ok(0) | Err(_) => return String::new(),
            Ok(len) => len,
        }
    };
    let units = (0..len).map(|index| unsafe { ptr.add(index).read_unaligned() });
    char::decode_utf16(units)
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Read a character connection attribute, whose `StringLength` ODBC defines in
/// **bytes** rather than characters (`SQLSetConnectAttr`, "Arguments").
///
/// The Driver Manager resolves `SQL_NTS` to a real byte count before the driver
/// is called, so treating the value as a character count silently reads twice
/// the intended number of `SQLWCHAR`s and appends garbage to the string. An odd
/// count cannot describe whole `SQLWCHAR`s, so it rounds down.
///
/// # Safety
/// - `ptr` must be readable for `byte_length` bytes, or up to and including the
///   first NUL terminator when `byte_length == SQL_NTS`.
/// - `byte_length` must be non-negative or exactly `SQL_NTS`.
pub(crate) unsafe fn read_utf16_attr(ptr: *const SqlWChar, byte_length: SqlInteger) -> String {
    if byte_length == SqlInteger::from(SQL_NTS) {
        return unsafe { read_utf16_long(ptr, byte_length) };
    }
    unsafe {
        read_utf16_long(
            ptr,
            byte_length / SqlInteger::try_from(size_of::<SqlWChar>()).unwrap_or(2),
        )
    }
}

/// Writes a string into a caller's character-attribute buffer following ODBC's
/// convention for `SQLGetConnectAttr`-family output: `buffer_length` and
/// `*string_length_ptr` are **byte** counts, the value is NUL-terminated inside
/// the buffer, and `*string_length_ptr` always reports the full length the value
/// needs — not the truncated length — so a caller can size a second call.
///
/// A null `value_ptr` is the documented length-query form and succeeds without
/// writing. Truncation posts `01004` and returns `SQL_SUCCESS_WITH_INFO`,
/// matching msodbcsql's `fCopyStrToBuffer` path (`sqlcmisc.cpp:3176`).
///
/// # Safety
/// - `value_ptr`, if non-null, must be writable for `buffer_length` bytes.
/// - `string_length_ptr`, if non-null, must be writable for one `SQLINTEGER`.
pub(crate) unsafe fn write_wide_attr(
    state: &mut impl HasDiagnostics,
    value_ptr: *mut SqlWChar,
    buffer_length: SqlInteger,
    string_length_ptr: *mut SqlInteger,
    value: &str,
) -> SqlReturn {
    let utf16: Vec<SqlWChar> = value.encode_utf16().collect();
    let byte_len = utf16.len() * size_of::<SqlWChar>();
    unsafe {
        write_if_some(
            string_length_ptr,
            SqlInteger::try_from(byte_len).unwrap_or(SqlInteger::MAX),
        );
    }

    // A negative buffer length is nonsensical for a write; treat it as no room
    // rather than wrapping into a huge capacity.
    let capacity = usize::try_from(buffer_length).unwrap_or(0) / size_of::<SqlWChar>();
    if unsafe { copy_with_nul(value_ptr, capacity, &utf16) } {
        post_diag(state, WARN_STRING_TRUNCATION);
        return SQL_SUCCESS_WITH_INFO;
    }
    SQL_SUCCESS
}

/// Rewrites ODBC `?` parameter markers to SQL Server named markers (`@P1`,
/// `@P2`, …) and returns the rewritten SQL together with the marker count.
///
/// `?` inside string literals (`'…'`), quoted identifiers (`"…"` / `[…]`), and
/// comments (`-- …` to end of line, `/* … */`) is left untouched. `''`, `""`,
/// and `]]` are treated as escaped quote characters, not delimiters. Markers are
/// numbered 1-based in source order, matching the `@P1…` names used to build the
/// `sp_prepare` parameter declaration.
///
/// This intentionally mirrors msodbcsql's marker lexer
/// (`ComputeParamInfo` / `CParamOffsetInfo::GetParameterInfo` in `sqlccmd.cpp`)
/// for behavioral parity, including two deliberate quirks that differ from a
/// strict T-SQL lexer:
/// - **Block comments do not nest** — scanning stops at the first `*/`, so a `?`
///   between an inner `*/` and the outer `*/` in `/* … /* … */ ? … */` is
///   treated as a marker
/// - **`--(* … *)--` vendor canonical-extension escape is not a comment** — a
///   `--` that opens `--(*`, or that is immediately preceded by `*)`, is passed
///   through rather than starting a line comment. A shared consequence is that
///   `COUNT(*)--…` is *not* treated as a line comment (a `?` inside it is
///   counted), matching msodbcsql.
///
/// This is phase 2 of statement preparation. Phase 1,
/// [`crate::api::escape::translate_escapes`], runs first on the execution path
/// on the `CodeScan` lexer. This function lexes bytes instead, skipping to
/// the next delimiter and copying whole spans, because it runs on every
/// execute over the full statement text. Its classification must stay
/// identical to `CodeScan`'s; `rewrite_param_markers_reference` is the
/// differential oracle the tests and the escape fuzz target hold it to.
/// `SQLNativeSql` runs phase 1 only.
///
/// Every delimiter is ASCII and UTF-8 never reuses an ASCII byte inside a
/// multi-byte character, so byte offsets found here are always char
/// boundaries.
pub(crate) fn rewrite_param_markers(sql: &str) -> (String, usize) {
    let bytes = sql.as_bytes();
    if !bytes.contains(&b'?') {
        return (sql.to_owned(), 0);
    }

    let mut out = String::with_capacity(sql.len() + 8);
    let mut count: usize = 0;
    let mut copied = 0;
    let mut at = 0;
    // One past the most recent block comment's `*/`, for the `*)--` look-behind.
    let mut block_comment_end = None;

    while let Some(skip) = bytes[at..]
        .iter()
        .position(|&b| matches!(b, b'?' | b'\'' | b'"' | b'[' | b'-' | b'/'))
    {
        at += skip;
        match bytes[at] {
            b'?' => {
                out.push_str(&sql[copied..at]);
                count += 1;
                // Writing to a String cannot fail.
                let _ = write!(out, "@P{count}");
                at += 1;
                copied = at;
            }
            b'\'' => at = skip_quoted(bytes, at + 1, b'\''),
            b'"' => at = skip_quoted(bytes, at + 1, b'"'),
            b'[' => at = skip_quoted(bytes, at + 1, b']'),
            b'-' if bytes.get(at + 1) == Some(&b'-')
                && !is_canonical_extension_dash(bytes, at, block_comment_end) =>
            {
                at = bytes[at + 2..]
                    .iter()
                    .position(|&b| b == b'\n' || b == b'\r')
                    .map_or(bytes.len(), |end| at + 2 + end + 1);
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                at = match sql[at + 2..].find("*/") {
                    Some(end) => {
                        let close = at + 2 + end + 2;
                        block_comment_end = Some(close);
                        close
                    }
                    None => bytes.len(),
                };
            }
            _ => at += 1,
        }
    }
    out.push_str(&sql[copied..]);

    (out, count)
}

/// Returns the offset just past the closer of a quoted region whose body
/// starts at `from`, treating a doubled closer as an escaped one. An
/// unterminated region runs to the end of the text.
fn skip_quoted(bytes: &[u8], mut from: usize, closer: u8) -> usize {
    while let Some(i) = bytes[from..].iter().position(|&b| b == closer) {
        let close = from + i;
        if bytes.get(close + 1) != Some(&closer) {
            return close + 1;
        }
        from = close + 2;
    }
    bytes.len()
}

/// Whether the code `--` at `at` stays code because it opens `--(*` or closes
/// `*)--`.
///
/// `CodeScan` looks behind at the first character of each of its previous two
/// steps, not at raw characters. A `)` cannot end a multi-character step, so
/// the previous step is the `)` at `at - 1`. The step before it starts with
/// `*` either as a lone code `*` at `at - 2` or as the `*/` that closed a block
/// comment at `at - 1`. The second case makes `/*x*/)--` code where msodbcsql's
/// raw look-behind sees `/)` and starts a comment; keep it until that parity
/// gap is fixed in `CodeScan` too.
fn is_canonical_extension_dash(bytes: &[u8], at: usize, block_comment_end: Option<usize>) -> bool {
    let opens = bytes.get(at + 2) == Some(&b'(') && bytes.get(at + 3) == Some(&b'*');
    let closes = at >= 2
        && bytes[at - 1] == b')'
        && (bytes[at - 2] == b'*' || block_comment_end == Some(at - 1));
    opens || closes
}

/// The step-by-step `CodeScan` rewrite that [`rewrite_param_markers`]
/// replaced, kept as its differential oracle.
#[cfg(any(test, fuzzing))]
pub(crate) fn rewrite_param_markers_reference(sql: &str) -> (String, usize) {
    let mut out = String::with_capacity(sql.len() + 8);
    let mut count: usize = 0;
    let mut scan = CodeScan::new(sql);

    while let Some(step) = scan.next_step() {
        if step.code && step.ch == '?' {
            count += 1;
            out.push_str("@P");
            out.push_str(&count.to_string());
        } else {
            out.push_str(&sql[step.start..step.end]);
        }
    }

    (out, count)
}

#[cfg(test)]
mod tests {
    use super::{
        copy_cp1252_with_nul, copy_utf16_with_nul, copy_utf16le_with_nul, copy_with_nul, is_cp1252,
        is_high_surrogate, is_low_surrogate, is_surrogate_pair, read_utf16, read_utf16_attr,
        read_utf16_long, read_utf16_long_reference, rewrite_param_markers,
        rewrite_param_markers_reference, write_if_some,
    };
    use crate::api::odbc_types::{SQL_NTS, SqlInteger, SqlSmallInt, SqlWChar};

    #[test]
    fn cp1252_eligibility_uses_the_resolved_encoding() {
        use mssql_tds::datatypes::sql_string::EncodingType;
        use mssql_tds::token::tokens::SqlCollation;
        for (lcid, expected) in [
            (0x0409, true),
            (0x0407, true),
            (0x0419, false),
            (0x0411, false),
        ] {
            let encoding = EncodingType::LcidBased(SqlCollation {
                info: lcid,
                lcid_language_id: lcid as i32,
                col_flags: 0,
                sort_id: 0,
            });
            assert_eq!(is_cp1252(&encoding), expected);
        }
        for encoding in [
            EncodingType::Utf8,
            EncodingType::Utf16,
            EncodingType::DelayedSet,
        ] {
            assert!(!is_cp1252(&encoding));
        }
    }

    #[test]
    fn surrogate_checks_match_utf16_decoding() {
        for unit in 0..=u16::MAX {
            let mut high_candidate = char::decode_utf16([unit, 0xDC00]);
            let high =
                matches!(high_candidate.next(), Some(Ok(_))) && high_candidate.next().is_none();
            assert_eq!(is_high_surrogate(unit), high, "unit={unit:#06x}");
            assert_eq!(is_surrogate_pair(unit, 0xDC00), high, "unit={unit:#06x}");

            let mut low_candidate = char::decode_utf16([0xD800, unit]);
            let low = matches!(low_candidate.next(), Some(Ok(_))) && low_candidate.next().is_none();
            assert_eq!(is_low_surrogate(unit), low, "unit={unit:#06x}");
            assert_eq!(is_surrogate_pair(0xD800, unit), low, "unit={unit:#06x}");
        }
    }

    #[test]
    fn cp1252_copy_all_bytes_across_scratch_boundaries() {
        let bytes: Vec<u8> = (0..=255).cycle().take(1025).collect();
        assert!(bytes.len() > super::CP1252_SCRATCH_UNITS * 2);
        let expected: Vec<u16> = mssql_tds::encoding_rs::WINDOWS_1252
            .decode_without_bom_handling(&bytes)
            .0
            .encode_utf16()
            .collect();
        assert_eq!(expected.len(), bytes.len());
        assert_eq!(expected[0x80], 0x20AC);
        assert_eq!(&expected[0x91..=0x94], &[0x2018, 0x2019, 0x201C, 0x201D]);
        for unit in [0x81_u16, 0x8D, 0x8F, 0x90, 0x9D] {
            assert_eq!(expected[usize::from(unit)], unit);
        }
        for capacity in [0, 1, 2, 255, 256, 257, 258, 1025, 1026, 1027] {
            let mut actual = vec![0xAAAA; capacity + 1];
            let truncated = unsafe { copy_cp1252_with_nul(actual.as_mut_ptr(), capacity, &bytes) };
            let copied = bytes.len().min(capacity.saturating_sub(1));
            assert_eq!(truncated, copied < bytes.len());
            assert_eq!(&actual[..copied], &expected[..copied]);
            if capacity > 0 {
                assert_eq!(actual[copied], 0);
            }
            assert_eq!(actual[capacity], 0xAAAA);
        }
        assert!(!unsafe { copy_cp1252_with_nul(std::ptr::null_mut(), 0, &bytes) });
    }

    #[test]
    fn utf16le_copy_preserves_every_single_code_unit() {
        for unit in 0..=u16::MAX {
            let mut out = [0xAAAA; 3];
            assert!(!unsafe { copy_utf16le_with_nul(out.as_mut_ptr(), 2, &unit.to_le_bytes()) });
            assert_eq!(out, [unit, 0, 0xAAAA], "unit={unit:#06x}");
        }
    }

    #[test]
    fn utf16le_copy_preserves_pairs_at_byte_offsets() {
        let units = [
            0, 0x7f, 0x80, 0xd7ff, 0xd800, 0xdbff, 0xdc00, 0xdfff, 0xe000, 0xffff,
        ];
        for first in units {
            for second in units {
                let pair = [first, second];
                let mut bytes = vec![0xff];
                bytes.extend(pair.into_iter().flat_map(u16::to_le_bytes));
                let mut storage = crate::test_support::AlignedBuffer([0xAA_u8; 9]);
                let out = &mut storage.0;
                let destination = out.as_mut_ptr().wrapping_add(1).cast::<SqlWChar>();
                assert!(!destination.is_aligned());
                assert!(!unsafe { copy_utf16le_with_nul(destination, 3, &bytes[1..]) });
                assert_eq!(&out[1..5], &bytes[1..]);
                assert_eq!(&out[5..], &[0, 0, 0xAA, 0xAA]);
                assert_eq!(out[0], 0xAA);
            }
        }
    }

    mod memory_safety {
        use super::*;
        use crate::api::odbc_types::SqlLen;
        use crate::test_support::AlignedBuffer;
        use std::mem::MaybeUninit;

        #[test]
        fn cp1252_copy_preserves_prefixes_and_unaligned_capacity() {
            for bytes in [
                &b""[..],
                b"A",
                b"\x80\x81\x91\x9D\0",
                b"\xEF\xBB\xBFA",
                b"\xFF\xFEA\0",
                b"\xFE\xFFA\0",
            ] {
                let units: Vec<u16> = mssql_tds::encoding_rs::WINDOWS_1252
                    .decode_without_bom_handling(bytes)
                    .0
                    .encode_utf16()
                    .collect();
                assert_eq!(units.len(), bytes.len());
                for capacity in 0..=units.len() + 2 {
                    for _ in 0..2 {
                        let mut storage = AlignedBuffer([0xA5_u8; 19]);
                        let dst = storage.0.as_mut_ptr().wrapping_add(1).cast::<u16>();
                        assert!(!dst.is_aligned());
                        let truncated = unsafe { copy_cp1252_with_nul(dst, capacity, bytes) };
                        assert_eq!(truncated, units.len() > capacity.saturating_sub(1));
                        let mut expected = [0xA5; 19];
                        if capacity > 0 {
                            for (i, unit) in units
                                .iter()
                                .copied()
                                .take(capacity - 1)
                                .chain(std::iter::once(0))
                                .enumerate()
                            {
                                expected[1 + i * 2..3 + i * 2].copy_from_slice(&unit.to_ne_bytes());
                            }
                        }
                        assert_eq!(storage.0, expected);
                    }
                }
            }
        }

        #[test]
        fn wide_copies_respect_capacity_at_a_byte_offset() {
            for text in ["", "a", "a\u{1f600}b"] {
                let source: Vec<u16> = text.encode_utf16().collect();
                let bytes: Vec<u8> = source.iter().flat_map(|unit| unit.to_le_bytes()).collect();
                for encoding in 0..3 {
                    for capacity in 0..=source.len() + 2 {
                        let mut storage = AlignedBuffer([0xA5u8; 17]);
                        assert!(capacity * size_of::<u16>() < storage.0.len());
                        for _ in 0..2 {
                            let ptr = storage.0.as_mut_ptr().wrapping_add(1).cast::<u16>();
                            assert!(!ptr.is_aligned());
                            // The displaced destination has room for every declared unit.
                            let truncated = unsafe {
                                match encoding {
                                    0 => copy_with_nul(ptr, capacity, &source),
                                    1 => copy_utf16_with_nul(ptr, capacity, text),
                                    _ => copy_utf16le_with_nul(ptr, capacity, &bytes),
                                }
                            };
                            assert_eq!(truncated, source.len() > capacity.saturating_sub(1));
                            let mut expected = [0xA5; 17];
                            if capacity != 0 {
                                for (i, unit) in source
                                    .iter()
                                    .copied()
                                    .take(capacity - 1)
                                    .chain(std::iter::once(0))
                                    .enumerate()
                                {
                                    expected[1 + i * 2..1 + (i + 1) * 2]
                                        .copy_from_slice(&unit.to_ne_bytes());
                                }
                            }
                            assert_eq!(storage.0, expected);
                        }
                    }
                }
            }
        }

        #[test]
        fn wide_copies_initialize_only_the_written_prefix() {
            let text = "a\u{1f600}b";
            let source: Vec<u16> = text.encode_utf16().collect();
            let bytes: Vec<u8> = source.iter().flat_map(|unit| unit.to_le_bytes()).collect();
            for encoding in 0..3 {
                for capacity in [0usize, 1, 2, 5] {
                    let mut storage = [MaybeUninit::<u16>::uninit(); 5];
                    let ptr = storage.as_mut_ptr().cast::<u16>();
                    // The output is writable but has no initialized value to read.
                    let truncated = unsafe {
                        match encoding {
                            0 => copy_with_nul(ptr, capacity, &source),
                            1 => copy_utf16_with_nul(ptr, capacity, text),
                            _ => copy_utf16le_with_nul(ptr, capacity, &bytes),
                        }
                    };
                    assert_eq!(truncated, source.len() > capacity.saturating_sub(1));
                    if capacity != 0 {
                        let expected = source
                            .iter()
                            .copied()
                            .take(capacity - 1)
                            .chain(std::iter::once(0));
                        for (actual, expected) in storage.iter().zip(expected) {
                            // Only the copied prefix and its terminator are initialized.
                            assert_eq!(unsafe { actual.assume_init() }, expected);
                        }
                    }
                }
            }
        }

        #[test]
        fn scalar_out_parameter_writes_stay_inside_the_unaligned_slot() {
            let mut storage = AlignedBuffer([0xA5u8; 24]);
            for value in [SqlLen::MIN, 42, SqlLen::MAX] {
                let ptr = storage.0.as_mut_ptr().wrapping_add(1).cast::<SqlLen>();
                assert!(!ptr.is_aligned());
                // The slot is writable for one SqlLen, independently of its alignment.
                unsafe { write_if_some(ptr, value) };
                let mut expected = [0xA5; 24];
                expected[1..1 + size_of::<SqlLen>()].copy_from_slice(&value.to_ne_bytes());
                assert_eq!(storage.0, expected);
            }
        }

        #[test]
        fn utf16_reads_stop_at_the_initialized_extent() {
            for offset in [0, 1] {
                let mut storage = AlignedBuffer([MaybeUninit::<u8>::uninit(); 8]);
                let ptr = storage.0.as_mut_ptr().wrapping_add(offset).cast::<u16>();
                assert_eq!(ptr.is_aligned(), offset == 0);
                // Two initialized units, including the terminator; the tail is unreadable.
                unsafe {
                    ptr.write_unaligned(u16::from(b'a'));
                    ptr.add(1).write_unaligned(0);
                }
                for _ in 0..2 {
                    unsafe {
                        assert_eq!(read_utf16(ptr, SQL_NTS), "a");
                        assert_eq!(read_utf16_long(ptr, SqlInteger::from(SQL_NTS)), "a");
                        assert_eq!(read_utf16_attr(ptr, SqlInteger::from(SQL_NTS)), "a");
                        assert_eq!(read_utf16(ptr, 2), "a\0");
                        assert_eq!(read_utf16_long(ptr, 2), "a\0");
                        assert_eq!(read_utf16_attr(ptr, 4), "a\0");
                    }
                }
            }
        }

        #[test]
        fn utf16_readers_accept_unaligned_initialized_input() {
            for text in ["", "master", "a\u{1f600}b", "a\0b"] {
                let units: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                for offset in [0, 1] {
                    let mut storage = AlignedBuffer([MaybeUninit::<u8>::uninit(); 33]);
                    for (index, byte) in
                        units.iter().flat_map(|unit| unit.to_ne_bytes()).enumerate()
                    {
                        storage.0[offset + index].write(byte);
                    }
                    let ptr = storage.0.as_ptr().wrapping_add(offset).cast::<SqlWChar>();
                    assert_eq!(ptr.is_aligned(), offset == 0);
                    let count = SqlSmallInt::try_from(units.len() - 1).unwrap();
                    let bytes = SqlInteger::from(count) * 2;
                    let terminated = text.split('\0').next().unwrap();
                    // The payload and terminator are initialized; the tail is not.
                    unsafe {
                        assert_eq!(read_utf16(ptr, count), text);
                        assert_eq!(read_utf16_long(ptr, SqlInteger::from(count)), text);
                        assert_eq!(read_utf16_attr(ptr, bytes), text);
                        assert_eq!(read_utf16_attr(ptr, bytes + 1), text);
                        assert_eq!(read_utf16(ptr, SQL_NTS), terminated);
                        assert_eq!(read_utf16_long(ptr, SqlInteger::from(SQL_NTS)), terminated);
                        assert_eq!(read_utf16_attr(ptr, SqlInteger::from(SQL_NTS)), terminated);
                    }
                }
            }
        }

        #[test]
        fn unaligned_utf16_read_preserves_lossy_decoding() {
            let cases: &[(&[u16], &str)] = &[
                (
                    &[0x61, 0xD83D, 0xDE00, 0xD800, 0x62, 0xDC00, 0, 0x63, 0],
                    "a\u{1f600}\u{fffd}b\u{fffd}",
                ),
                (&[0xD800, 0x0061, 0xDC00, 0], "\u{fffd}a\u{fffd}"),
            ];
            for &(units, terminated) in cases {
                for offset in [0, 1] {
                    let mut storage = AlignedBuffer([MaybeUninit::<u8>::uninit(); 33]);
                    for (index, byte) in
                        units.iter().flat_map(|unit| unit.to_ne_bytes()).enumerate()
                    {
                        storage.0[offset + index].write(byte);
                    }
                    let ptr = storage.0.as_ptr().wrapping_add(offset).cast::<SqlWChar>();
                    assert_eq!(ptr.is_aligned(), offset == 0);
                    for length in 0..units.len() {
                        let expected = String::from_utf16_lossy(&units[..length]);
                        let chars = SqlSmallInt::try_from(length).unwrap();
                        let bytes = SqlInteger::try_from(length * 2).unwrap();
                        // Every declared byte is initialized, including the odd trailing byte.
                        unsafe {
                            assert_eq!(read_utf16(ptr, chars), expected);
                            assert_eq!(read_utf16_long(ptr, SqlInteger::from(chars)), expected);
                            assert_eq!(read_utf16_attr(ptr, bytes), expected);
                            assert_eq!(read_utf16_attr(ptr, bytes + 1), expected);
                        }
                    }
                    unsafe {
                        assert_eq!(read_utf16(ptr, SQL_NTS), terminated);
                        assert_eq!(read_utf16_long(ptr, SqlInteger::from(SQL_NTS)), terminated);
                        assert_eq!(read_utf16_attr(ptr, SqlInteger::from(SQL_NTS)), terminated);
                    }
                }
            }
        }
    }

    #[test]
    fn rewrite_no_markers_is_unchanged() {
        let (out, n) = rewrite_param_markers("SELECT 1");
        assert_eq!(out, "SELECT 1");
        assert_eq!(n, 0);
    }

    /// The `SQLINTEGER`-width reader must agree with the `SQLSMALLINT` one on
    /// every form: explicit counts, `SQL_NTS`, and the empty string.
    #[test]
    fn read_utf16_long_matches_the_narrow_reader() {
        let buf: Vec<SqlWChar> = "master\0".encode_utf16().collect();
        let ptr = buf.as_ptr();
        for len in 0..=6i16 {
            assert_eq!(
                unsafe { read_utf16_long(ptr, SqlInteger::from(len)) },
                unsafe { read_utf16(ptr, len) },
                "length {len}"
            );
        }
        assert_eq!(
            unsafe { read_utf16_long(ptr, SqlInteger::from(SQL_NTS)) },
            "master"
        );
    }

    #[test]
    fn read_utf16_long_reads_past_an_embedded_nul_when_given_a_count() {
        // An explicit count is authoritative: an embedded NUL does not end it.
        let buf: Vec<SqlWChar> = vec![b'a' as u16, 0, b'b' as u16];
        let read = unsafe { read_utf16_long(buf.as_ptr(), 3) };
        assert_eq!(read.chars().count(), 3);
        // Whereas SQL_NTS stops at the first NUL.
        assert_eq!(
            unsafe { read_utf16_long(buf.as_ptr(), SqlInteger::from(SQL_NTS)) },
            "a"
        );
    }

    use crate::test_support::SplitMix64;

    /// Unit classes the chunked decoder treats differently: ASCII edges,
    /// BMP scalars, noncharacters, BOM, paired and unpaired surrogates, NUL.
    const DECODE_ALPHABET: &[u16] = &[
        0x41, 0x7F, 0x80, 0xE9, 0x07FF, 0x0800, 0x6771, 0xFFFE, 0xFFFF, 0xFEFF, 0xD83D, 0xDE00,
        0xD800, 0xDBFF, 0xDC00, 0xDFFF, 0,
    ];

    /// Compares the chunked reader with its oracle at both alignments, with
    /// an explicit count and with `SQL_NTS`.
    fn assert_read_matches_reference(units: &[u16]) {
        let mut storage = vec![0_u16; units.len() + 2];
        for offset in [0, 1] {
            let base = storage.as_mut_ptr().cast::<u8>().wrapping_add(offset);
            for (index, unit) in units.iter().chain(&[0]).enumerate() {
                unsafe { base.cast::<u16>().add(index).write_unaligned(*unit) };
            }
            let ptr = base.cast::<SqlWChar>().cast_const();
            let len = SqlInteger::try_from(units.len()).unwrap();
            for length in [len, SqlInteger::from(SQL_NTS)] {
                assert_eq!(
                    unsafe { read_utf16_long(ptr, length) },
                    unsafe { read_utf16_long_reference(ptr, length) },
                    "{units:04X?} offset {offset} length {length}"
                );
            }
        }
    }

    fn random_units(rng: &mut SplitMix64) -> Vec<u16> {
        let len = rng.below(301);
        match rng.below(3) {
            0 => (0..len)
                .map(|_| match rng.below(8) {
                    0 => DECODE_ALPHABET[rng.below(DECODE_ALPHABET.len())],
                    _ => 1 + rng.below(0x7F) as u16,
                })
                .collect(),
            1 => (0..len)
                .map(|_| DECODE_ALPHABET[rng.below(DECODE_ALPHABET.len())])
                .collect(),
            _ => (0..len).map(|_| rng.next() as u16).collect(),
        }
    }

    /// One of sixteen 62.5k-input shards, so the 1M inputs stay inside
    /// nextest's per-test timeout under coverage instrumentation.
    fn chunked_decode_shard(shard: u64) {
        let mut rng = SplitMix64(0x7574_6631_362D_7264 ^ shard);
        for _ in 0..62_500 {
            assert_read_matches_reference(&random_units(&mut rng));
        }
    }

    macro_rules! chunked_decode_shards {
        ($($name:ident = $shard:literal),* $(,)?) => {
            $(
                #[test]
                fn $name() {
                    chunked_decode_shard($shard);
                }
            )*
        };
    }

    chunked_decode_shards! {
        chunked_utf16_read_matches_scalar_decode_0 = 0,
        chunked_utf16_read_matches_scalar_decode_1 = 1,
        chunked_utf16_read_matches_scalar_decode_2 = 2,
        chunked_utf16_read_matches_scalar_decode_3 = 3,
        chunked_utf16_read_matches_scalar_decode_4 = 4,
        chunked_utf16_read_matches_scalar_decode_5 = 5,
        chunked_utf16_read_matches_scalar_decode_6 = 6,
        chunked_utf16_read_matches_scalar_decode_7 = 7,
        chunked_utf16_read_matches_scalar_decode_8 = 8,
        chunked_utf16_read_matches_scalar_decode_9 = 9,
        chunked_utf16_read_matches_scalar_decode_10 = 10,
        chunked_utf16_read_matches_scalar_decode_11 = 11,
        chunked_utf16_read_matches_scalar_decode_12 = 12,
        chunked_utf16_read_matches_scalar_decode_13 = 13,
        chunked_utf16_read_matches_scalar_decode_14 = 14,
        chunked_utf16_read_matches_scalar_decode_15 = 15,
    }

    #[test]
    fn surrogates_at_every_chunk_edge_decode_like_scalar_decode() {
        let patterns: &[&[u16]] = &[
            &[0xD83D, 0xDE00],
            &[0xD83D],
            &[0xDE00],
            &[0xD83D, 0xD83D, 0xDE00],
            &[0xD83D, 0x41],
            &[0xDE00, 0xD83D],
            &[0xE9],
            &[0x6771, 0xD83D, 0xDE00],
        ];
        for &pattern in patterns {
            for prefix in 0..=200 {
                for suffix in [0, 1, 62, 63, 64, 65] {
                    let units: Vec<u16> = std::iter::repeat_n(0x61, prefix)
                        .chain(pattern.iter().copied())
                        .chain(std::iter::repeat_n(0x62, suffix))
                        .collect();
                    assert_read_matches_reference(&units);
                }
            }
        }
        let paired: Vec<u16> = "😀".encode_utf16().collect();
        let mut units = vec![0x61; 63];
        units.extend_from_slice(&paired);
        units.push(0x62);
        assert_eq!(
            unsafe { read_utf16_long(units.as_ptr(), 66) },
            format!("{}😀b", "a".repeat(63))
        );
    }

    #[test]
    fn chunked_utf16_read_handles_16_kib_statements() {
        let mut rng = SplitMix64(0x0016_4B1B_D7C0);
        for _ in 0..64 {
            let mut units: Vec<u16> = (0..16_384).map(|_| 0x20 + rng.below(0x5F) as u16).collect();
            for _ in 0..rng.below(8) {
                let at = rng.below(units.len());
                units[at] = DECODE_ALPHABET[rng.below(DECODE_ALPHABET.len() - 1)];
            }
            assert_read_matches_reference(&units);
        }
    }

    #[test]
    fn read_utf16_attr_treats_the_length_as_bytes() {
        let buf: Vec<SqlWChar> = "masterdb".encode_utf16().collect();
        // 12 bytes is six characters, not twelve.
        assert_eq!(unsafe { read_utf16_attr(buf.as_ptr(), 12) }, "master");
        // An odd count rounds down to whole units rather than over-reading.
        assert_eq!(unsafe { read_utf16_attr(buf.as_ptr(), 13) }, "master");
        assert_eq!(unsafe { read_utf16_attr(buf.as_ptr(), 0) }, "");
    }

    #[test]
    fn read_utf16_attr_still_honors_sql_nts() {
        let buf: Vec<SqlWChar> = "master".encode_utf16().chain(std::iter::once(0)).collect();
        assert_eq!(
            unsafe { read_utf16_attr(buf.as_ptr(), SqlInteger::from(SQL_NTS)) },
            "master"
        );
    }

    /// A zero length reads nothing, so the pointer must never be dereferenced —
    /// not even to form an empty slice, which still requires alignment and so
    /// aborts the process under Rust's UB checks. msodbcsql accepts a
    /// placeholder pointer with a zero length, and an ODBC driver that aborts
    /// takes its host process down with it.
    #[test]
    fn zero_length_never_dereferences_the_pointer() {
        let hostile = std::ptr::without_provenance::<SqlWChar>(1);
        assert_eq!(unsafe { read_utf16_long(hostile, 0) }, "");
        assert_eq!(unsafe { read_utf16_attr(hostile, 0) }, "");
        // An odd byte count below one whole SQLWCHAR is also nothing to read.
        assert_eq!(unsafe { read_utf16_attr(hostile, 1) }, "");
    }

    /// A null pointer is an empty value rather than a fault, for the same
    /// reason.
    #[test]
    fn null_pointer_reads_as_empty() {
        let null = std::ptr::null::<SqlWChar>();
        assert_eq!(unsafe { read_utf16_long(null, 4) }, "");
        assert_eq!(
            unsafe { read_utf16_long(null, SqlInteger::from(SQL_NTS)) },
            ""
        );
        assert_eq!(unsafe { read_utf16_attr(null, 8) }, "");
    }

    /// A negative length that is not `SQL_NTS` is a caller error the entry
    /// points reject with `HY090`; the reader must not turn it into a huge
    /// slice on the way there.
    #[test]
    fn negative_length_reads_as_empty() {
        let buf: Vec<SqlWChar> = "master".encode_utf16().collect();
        assert_eq!(unsafe { read_utf16_long(buf.as_ptr(), -7) }, "");
    }

    #[test]
    fn rewrite_single_marker() {
        let (out, n) = rewrite_param_markers("SELECT * FROM t WHERE id = ?");
        assert_eq!(out, "SELECT * FROM t WHERE id = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_multiple_markers_numbered_in_order() {
        let (out, n) = rewrite_param_markers("a = ? AND b = ? OR c = ?");
        assert_eq!(out, "a = @P1 AND b = @P2 OR c = @P3");
        assert_eq!(n, 3);
    }

    #[test]
    fn rewrite_skips_single_quoted_literal() {
        let (out, n) = rewrite_param_markers("SELECT '?' AS q, col WHERE x = ?");
        assert_eq!(out, "SELECT '?' AS q, col WHERE x = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_skips_escaped_quote_in_literal() {
        let (out, n) = rewrite_param_markers("WHERE a = '''?''' AND b = ?");
        assert_eq!(out, "WHERE a = '''?''' AND b = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_skips_bracket_identifier() {
        let (out, n) = rewrite_param_markers("SELECT [a?b] FROM t WHERE x = ?");
        assert_eq!(out, "SELECT [a?b] FROM t WHERE x = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_skips_double_quoted_identifier() {
        let (out, n) = rewrite_param_markers("SELECT \"a?b\" WHERE x = ?");
        assert_eq!(out, "SELECT \"a?b\" WHERE x = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_skips_doubled_double_quote_in_identifier() {
        let (out, n) = rewrite_param_markers("SELECT \"a\"\"?\"\"b\" WHERE x = ?");
        assert_eq!(out, "SELECT \"a\"\"?\"\"b\" WHERE x = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_skips_doubled_bracket_in_identifier() {
        let (out, n) = rewrite_param_markers("SELECT [a]]?]]b] WHERE x = ?");
        assert_eq!(out, "SELECT [a]]?]]b] WHERE x = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_skips_line_comment() {
        let (out, n) = rewrite_param_markers("SELECT 1 -- ? not a param\nWHERE x = ?");
        assert_eq!(out, "SELECT 1 -- ? not a param\nWHERE x = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_line_comment_ends_on_carriage_return() {
        let (out, n) = rewrite_param_markers("SELECT 1 -- ? not a param\rWHERE x = ?");
        assert_eq!(out, "SELECT 1 -- ? not a param\rWHERE x = @P1");
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_skips_block_comment_until_first_close() {
        // Block comments do not nest (msodbcsql parity)
        let (out, n) = rewrite_param_markers("/* a /* ? */ ? */ x = ?");
        assert_eq!(out, "/* a /* ? */ @P1 */ x = @P2");
        assert_eq!(n, 2);
    }

    #[test]
    fn rewrite_count_star_line_comment_is_not_a_comment_msodbcsql_parity() {
        // Known quirk shared with msodbcsql: a `--` immediately preceded by `*)`
        // is treated as the close of a `--(* … *)--` canonical extension, not a
        // line comment. So `COUNT(*)--…` is NOT a comment and a `?` inside it is
        // counted as a marker. (A strict T-SQL lexer would treat it as a comment.)
        let (out, n) = rewrite_param_markers("SELECT COUNT(*)--has a ? here\nWHERE a = ?");
        assert_eq!(out, "SELECT COUNT(*)--has a @P1 here\nWHERE a = @P2");
        assert_eq!(n, 2);
    }

    #[test]
    fn rewrite_does_not_treat_canonical_extension_comment_syntax_as_comment() {
        let (out, n) = rewrite_param_markers(
            "SELECT --(* vendor (foo) product (bar) extension*)-- WHERE x = ?",
        );
        assert_eq!(
            out,
            "SELECT --(* vendor (foo) product (bar) extension*)-- WHERE x = @P1"
        );
        assert_eq!(n, 1);
    }

    #[test]
    fn rewrite_supports_question_equal_pattern() {
        let (out, n) = rewrite_param_markers("?= EXEC dbo.p ?");
        assert_eq!(out, "@P1= EXEC dbo.p @P2");
        assert_eq!(n, 2);
    }

    #[test]
    fn rewrite_supports_odbc_call_escape_with_return_marker() {
        let (out, n) = rewrite_param_markers("{?= call dbo.p(?)}");
        assert_eq!(out, "{@P1= call dbo.p(@P2)}");
        assert_eq!(n, 2);
    }

    /// Lexer edge cases pinned to exact output, and to the CodeScan oracle.
    #[test]
    fn rewrite_pins_lexer_edge_cases() {
        for (sql, expected, count) in [
            // `--` after a block comment's `*/` and `)` stays code: CodeScan
            // looks behind at step starts, msodbcsql at raw characters.
            ("(1 /*x*/)--?", "(1 /*x*/)--@P1", 1),
            ("/*x*/*)--?", "/*x*/*)--@P1", 1),
            ("'*')--?", "'*')--?", 0),
            ("[*])--?", "[*])--?", 0),
            ("*)--?", "*)--@P1", 1),
            ("*)---?", "*)---?", 0),
            (")--?", ")--?", 0),
            ("--(", "--(", 0),
            ("--(?", "--(?", 0),
            ("--(\n?", "--(\n@P1", 1),
            ("--(*?", "--(*@P1", 1),
            ("--(*--?", "--(*--?", 0),
            ("--x\r?", "--x\r@P1", 1),
            ("/*/?", "/*/?", 0),
            ("/**/?", "/**/@P1", 1),
            ("]]?", "]]@P1", 1),
            ("[]]?]?", "[]]?]@P1", 1),
            ("'''?", "'''?", 0),
            ("?-", "@P1-", 1),
            ("?/", "@P1/", 1),
            ("?'", "@P1'", 1),
            ("?--", "@P1--", 1),
            ("?/*", "@P1/*", 1),
            ("?", "@P1", 1),
            ("?x?", "@P1x@P2", 2),
            ("東?'東?'?", "東@P1'東?'@P2", 2),
        ] {
            assert_eq!(
                rewrite_param_markers(sql),
                (expected.to_owned(), count),
                "{sql:?}"
            );
            assert_eq!(
                rewrite_param_markers_reference(sql),
                (expected.to_owned(), count),
                "{sql:?}"
            );
        }
    }

    #[test]
    fn write_if_some_writes_through_non_null_ptr() {
        let mut value: i32 = 0;
        unsafe { write_if_some(&mut value as *mut i32, 42) };
        assert_eq!(value, 42);
    }

    #[test]
    fn write_if_some_no_op_on_null() {
        // Must not deref or panic on null. Compile-only smoke test.
        unsafe { write_if_some::<i32>(std::ptr::null_mut(), 42) };
    }

    #[test]
    fn read_utf16_nts() {
        let input: Vec<u16> = "SELECT 1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let result = unsafe { read_utf16(input.as_ptr(), SQL_NTS) };
        assert_eq!(result, "SELECT 1");
    }

    #[test]
    fn read_utf16_explicit_length() {
        let input: Vec<u16> = "SELECT 1 EXTRA".encode_utf16().collect();
        let result = unsafe { read_utf16(input.as_ptr(), 8) };
        assert_eq!(result, "SELECT 1");
    }

    /// Helper: read NUL-terminated UTF-16 from a buffer, honoring an upper bound.
    fn read_until_nul(buf: &[SqlWChar]) -> String {
        let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        String::from_utf16(&buf[..len]).unwrap()
    }

    #[test]
    fn copy_null_dst_reports_no_truncation() {
        // Caller pattern: ColumnName=NULL → "size query", never truncation.
        let src: Vec<u16> = "hello".encode_utf16().collect();
        for buf_len in [0, 100] {
            let truncated = unsafe { copy_with_nul(std::ptr::null_mut(), buf_len, &src) };
            assert!(!truncated, "null dst must not report truncation");
        }
    }

    #[test]
    fn copy_utf16_encodes_without_splitting_semantics() {
        let mut buf = [0xDEAD; 5];
        let truncated = unsafe { copy_utf16_with_nul(buf.as_mut_ptr(), buf.len(), "a😀b") };
        assert!(!truncated);
        assert_eq!(&buf, &[b'a' as u16, 0xD83D, 0xDE00, b'b' as u16, 0]);
    }

    #[test]
    fn copy_utf16_matches_null_zero_and_truncation_rules() {
        assert!(!unsafe { copy_utf16_with_nul(std::ptr::null_mut(), 0, "abc") });

        let mut untouched = [0xDEAD];
        assert!(unsafe { copy_utf16_with_nul(untouched.as_mut_ptr(), 0, "abc") });
        assert_eq!(untouched, [0xDEAD]);

        let mut truncated = [0xDEAD; 3];
        assert!(unsafe { copy_utf16_with_nul(truncated.as_mut_ptr(), truncated.len(), "abc") });
        assert_eq!(truncated, [b'a' as u16, b'b' as u16, 0]);
    }

    #[test]
    fn copy_zero_buffer_leaves_buffer_untouched() {
        // buf_len=0: never write; truncated iff src is non-empty.
        let mut buf: [SqlWChar; 1] = [0xDEAD];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 0, &[]) };
        assert!(!truncated);
        assert_eq!(buf[0], 0xDEAD);

        let src: Vec<u16> = "x".encode_utf16().collect();
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 0, &src) };
        assert!(truncated);
        assert_eq!(buf[0], 0xDEAD);
    }

    #[test]
    fn copy_one_unit_buffer_writes_only_nul() {
        let src: Vec<u16> = "abc".encode_utf16().collect();
        let mut buf: [SqlWChar; 4] = [0xDEAD; 4];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 1, &src) };
        assert!(truncated);
        assert_eq!(buf[0], 0, "buf_len=1 means only the NUL fits");
        // Slots past the written NUL must not be touched.
        assert_eq!(&buf[1..], &[0xDEAD; 3]);
    }

    #[test]
    fn copy_exact_fit_writes_full_string_and_nul() {
        // buf_len == src.len() + 1: just enough; no truncation; nothing touched
        // past buf_len.
        let src: Vec<u16> = "abc".encode_utf16().collect();
        let mut buf: [SqlWChar; 5] = [0xDEAD; 5];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 4, &src) };
        assert!(!truncated);
        assert_eq!(read_until_nul(&buf[..4]), "abc");
        assert_eq!(buf[3], 0);
        assert_eq!(buf[4], 0xDEAD);
    }

    #[test]
    fn copy_oversized_buffer_does_not_touch_beyond_nul() {
        // buf_len > src.len() + 1: helper must NOT scribble past the NUL.
        let src: Vec<u16> = "ab".encode_utf16().collect();
        let mut buf: [SqlWChar; 8] = [0xDEAD; 8];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 8, &src) };
        assert!(!truncated);
        assert_eq!(read_until_nul(&buf), "ab");
        assert_eq!(buf[2], 0);
        assert_eq!(&buf[3..], &[0xDEAD; 5]);
    }

    #[test]
    fn copy_truncation_writes_partial_and_nul() {
        // buf_len <= src.len(): copy buf_len-1 units, write NUL at buf_len-1.
        let src: Vec<u16> = "abcdef".encode_utf16().collect();
        let mut buf: [SqlWChar; 4] = [0xDEAD; 4];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 4, &src) };
        assert!(truncated);
        assert_eq!(read_until_nul(&buf), "abc");
        assert_eq!(buf[3], 0);
    }

    #[test]
    fn copy_preserves_surrogate_pair_when_room() {
        // U+1F600 (😀) — surrogate pair D83D DE00. Also exercises BMP non-ASCII
        // ('a', 'b') in the same pass since copy_nonoverlapping is byte-level.
        let src: Vec<u16> = "a😀b".encode_utf16().collect();
        assert_eq!(src.len(), 4);
        let mut buf: [SqlWChar; 8] = [0xDEAD; 8];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 8, &src) };
        assert!(!truncated);
        assert_eq!(read_until_nul(&buf), "a😀b");
    }

    #[test]
    fn copy_truncation_can_split_surrogate_pair() {
        // Documents current behavior: helper copies units, not codepoints, so a
        // naive caller can be left with a lone high surrogate. Same as msodbcsql.
        let src: Vec<u16> = "😀".encode_utf16().collect();
        let mut buf: [SqlWChar; 2] = [0xDEAD; 2];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 2, &src) };
        assert!(truncated);
        assert_eq!(buf[0], 0xD83D);
        assert_eq!(buf[1], 0);
    }

    // Lock in that the generic helper works for narrow (`SQL_C_CHAR`) buffers,
    // not just wide ones.
    #[test]
    fn copy_u8_instantiation_truncates_and_terminates() {
        // Truncation case.
        let mut buf: [u8; 4] = [0xAA; 4];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 4, b"abcdef") };
        assert!(truncated);
        assert_eq!(&buf[..3], b"abc");
        assert_eq!(buf[3], 0);

        // Exact fit, with sentinel past buf_len untouched.
        let mut buf: [u8; 5] = [0xAA; 5];
        let truncated = unsafe { copy_with_nul(buf.as_mut_ptr(), 4, b"abc") };
        assert!(!truncated);
        assert_eq!(&buf[..3], b"abc");
        assert_eq!(buf[3], 0);
        assert_eq!(buf[4], 0xAA);
    }
}
