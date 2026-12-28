// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Character rendering of the numeric types whose text msodbcsql truncates by
//! the same rules — `decimal`, `numeric`, `money`, `smallmoney`, the integers
//! and `bit` — into a stack buffer, so delivery needs no `String` per value.

use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::datatypes::decoder::{DECIMAL_STR_LEN, DecimalParts};

use super::fetch_convert::money_scaled;

/// A number whose character form is digits, an optional sign and, for the
/// scaled types, one decimal point.
///
/// `real` and `float` are not included: msodbcsql renders them through
/// `DoubleToChar` with a fixed precision and exponents (`1.0E+20`), which this
/// driver does not match yet, so their truncation cannot match either
/// (AB#52369).
#[derive(Clone, Copy)]
pub(crate) enum ExactNumeric {
    Decimal(DecimalParts),
    /// `money` or `smallmoney`, as an integer scaled by 10^4.
    Money(i64),
    /// `tinyint`, `smallint`, `int`, `bigint` or `bit`.
    Integer(i64),
}

impl ExactNumeric {
    pub(crate) fn from_value(value: &ColumnValues) -> Option<Self> {
        match value {
            ColumnValues::Decimal(parts) | ColumnValues::Numeric(parts) => {
                Some(Self::Decimal(*parts))
            }
            ColumnValues::Money(m) => Some(Self::Money(money_scaled(m.lsb_part, m.msb_part))),
            ColumnValues::SmallMoney(m) => Some(Self::Money(i64::from(m.int_val))),
            ColumnValues::TinyInt(x) => Some(Self::Integer(i64::from(*x))),
            ColumnValues::SmallInt(x) => Some(Self::Integer(i64::from(*x))),
            ColumnValues::Int(x) => Some(Self::Integer(i64::from(*x))),
            ColumnValues::BigInt(x) => Some(Self::Integer(*x)),
            ColumnValues::Bit(x) => Some(Self::Integer(i64::from(*x))),
            _ => None,
        }
    }

    /// Renders the value's ASCII text as a suffix of `buf`.
    ///
    /// A value below one loses its leading zero (`.5000`, `-.0001`, and `.0000`
    /// for an exact zero), as msodbcsql renders it. Decimal and money reach that
    /// shape through separate code there, so both were verified:
    /// - `sqlccnvt.cpp` `numerictostring`: the digit loop breaks on
    ///   `number.data[0] == 0 && i <= 0`, so it never emits an integer-part
    ///   digit for a sub-one value.
    /// - `sqlccnvt.cpp` `BigintToChar`, called with `scale = 4` for money: loops
    ///   while `value != 0 || cch <= scale` and emits the separator at
    ///   `cch == scale`.
    ///
    /// `float` keeps its leading zero there (`DoubleToChar` adds it
    /// explicitly), which is one reason it is not an `ExactNumeric`.
    pub(crate) fn render(self, buf: &mut [u8; DECIMAL_STR_LEN]) -> &[u8] {
        let parts = match self {
            Self::Decimal(parts) => parts,
            // Scale 4 renders exactly what `money` text is, and scale 0 an
            // integer; `unsigned_abs` keeps `i64::MIN` representable.
            Self::Money(scaled) => {
                DecimalParts::new(scaled >= 0, 19, 4, u128::from(scaled.unsigned_abs()))
            }
            Self::Integer(value) => {
                DecimalParts::new(value >= 0, 19, 0, u128::from(value.unsigned_abs()))
            }
        };
        let mut start = DECIMAL_STR_LEN - parts.format_into(buf).len();
        if buf[start..].starts_with(b"0.") {
            start += 1;
        } else if buf[start..].starts_with(b"-0.") {
            start += 1;
            buf[start] = b'-';
        }
        &buf[start..]
    }

    pub(crate) fn is_money(self) -> bool {
        matches!(self, Self::Money(_))
    }
}

/// How a number's text fits a character buffer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TextFit<'a> {
    /// Delivered whole, after dropping only the trailing fractional zeros the
    /// buffer has no room for; its own length is reported.
    Fits(&'a [u8]),
    /// `01004`: this prefix is delivered and the full text's length reported.
    Truncated(&'a [u8]),
    /// `22003`: the integer digits do not fit.
    OutOfRange,
}

/// Fits `text`, as [`ExactNumeric::render`] produces it, into `capacity`
/// characters including the terminator, the way msodbcsql converts these
/// types to `SQL_C_CHAR` and `SQL_C_WCHAR`.
///
/// Source: `ConvertToChar` and `SizeToFit` in `odbc/sqlccnvt.cpp`. The rules
/// below are measured rather than read from it, because the release differs
/// from the `master` source for `decimal`: it reports `22003` less often, and a
/// truncated prefix never ends in the decimal point. Measured against msodbcsql
/// 18.7.1.1 (`SQL_DRIVER_VER` `18.07.0001`) for bound columns, procedure
/// output parameters and `SQLGetData` at buffer sizes up to 41 characters:
///
/// - A buffer of at most one character is `22003`.
/// - A value that does not fit first loses trailing fractional zeros, only as
///   many as it must, then a trailing decimal point. If it fits then, that is
///   success, not a truncation.
/// - Otherwise `22003` when the integer digits cannot fit: for money, when the
///   characters before the point (sign included) outnumber the buffer; for
///   decimal and the integers, when nothing but integer digits is left.
/// - Otherwise a truncated prefix and `01004`, with the full length reported.
///   A decimal's prefix does not end in a decimal point; money's may.
/// - A sub-one value in a buffer of two characters (three when negative) is
///   delivered as `0`.
///
/// `SQL_C_WCHAR` applies the same rules in UTF-16 units, except that msodbcsql
/// returns a decimal whose integer digits do not fit there as success with the
/// digits cut off; this driver reports `22003` as for `SQL_C_CHAR` (parity
/// deviation 58). For the integers msodbcsql reports `22003` on both targets.
pub(crate) fn fit_text(text: &[u8], money: bool, capacity: usize) -> TextFit<'_> {
    let room = capacity.saturating_sub(1);
    if room == 0 {
        return TextFit::OutOfRange;
    }
    if text.len() <= room {
        return TextFit::Fits(text);
    }
    let mut kept = text;
    if text.contains(&b'.') {
        while kept.len() > room && kept.last() == Some(&b'0') {
            kept = &kept[..kept.len() - 1];
        }
        kept = kept.strip_suffix(b".").unwrap_or(kept);
    }
    // Money text always carries four fractional digits after the point.
    if money && text.len().saturating_sub(5).max(1) > room {
        return TextFit::OutOfRange;
    }
    let zero =
        (capacity <= 2 && text.starts_with(b".")) || (capacity <= 3 && text.starts_with(b"-."));
    if kept.len() <= room {
        return TextFit::Fits(if zero { b"0" } else { kept });
    }
    if !money && !kept.contains(&b'.') {
        return TextFit::OutOfRange;
    }
    if zero {
        return TextFit::Truncated(b"0");
    }
    let shown = &text[..room];
    TextFit::Truncated(if money {
        shown
    } else {
        shown.strip_suffix(b".").unwrap_or(shown)
    })
}

/// The text `column_value_to_text` built before this module existed, kept as
/// an oracle that shares nothing with [`ExactNumeric::render`] beyond
/// `DecimalParts`' own formatter.
#[cfg(test)]
pub(crate) fn reference_text(value: &ColumnValues) -> String {
    let strip = |s: String| {
        if let Some(rest) = s.strip_prefix("0.") {
            format!(".{rest}")
        } else if let Some(rest) = s.strip_prefix("-0.") {
            format!("-.{rest}")
        } else {
            s
        }
    };
    let money = |scaled: i64| {
        let abs = scaled.unsigned_abs();
        let sign = if scaled < 0 { "-" } else { "" };
        format!("{sign}{}.{:04}", abs / 10_000, abs % 10_000)
    };
    match value {
        ColumnValues::Decimal(d) | ColumnValues::Numeric(d) => strip(d.to_decimal_string()),
        ColumnValues::Money(m) => strip(money(money_scaled(m.lsb_part, m.msb_part))),
        ColumnValues::SmallMoney(m) => strip(money(i64::from(m.int_val))),
        ColumnValues::TinyInt(x) => x.to_string(),
        ColumnValues::SmallInt(x) => x.to_string(),
        ColumnValues::Int(x) => x.to_string(),
        ColumnValues::BigInt(x) => x.to_string(),
        ColumnValues::Bit(x) => u8::from(*x).to_string(),
        other => unreachable!("not an exact numeric: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mssql_tds::datatypes::column_values::{SqlMoney, SqlSmallMoney};

    fn rendered(value: &ColumnValues) -> String {
        let number = ExactNumeric::from_value(value).expect("exact numeric");
        let mut buf = [0xA5; DECIMAL_STR_LEN];
        String::from_utf8(number.render(&mut buf).to_vec()).unwrap()
    }

    #[test]
    fn decimal_text_drops_the_sub_one_leading_zero() {
        for (is_positive, magnitude, scale, expected) in [
            (true, 5_000, 4, ".5000"),
            (false, 5_000, 4, "-.5000"),
            (true, 0, 4, ".0000"),
            (false, 0, 4, "-.0000"),
            (true, 0, 0, "0"),
            (false, 0, 0, "-0"),
            (true, 12_340_000, 6, "12.340000"),
            (false, 1, 38, "-.00000000000000000000000000000000000001"),
        ] {
            let value = ColumnValues::Decimal(DecimalParts::new(is_positive, 38, scale, magnitude));
            assert_eq!(rendered(&value), expected);
        }
    }

    #[test]
    fn decimal_text_matches_the_reference_across_scales_and_signs() {
        let mut magnitudes = vec![0_u128, 1, 5, 9, 10, 99_999, 10_u128.pow(38) - 1];
        for k in 1..=38 {
            magnitudes.extend([10_u128.pow(k) - 1, 10_u128.pow(k), 10_u128.pow(k) + 7]);
        }
        let mut checked = 0;
        // 39 and 45 exceed SQL Server's maximum; 45 is where `format_into`
        // clamps, and 255 is the widest a wire byte can claim.
        for scale in (0..=38).chain([39, 45, 46, 255]) {
            for &magnitude in &magnitudes {
                for is_positive in [true, false] {
                    let parts = DecimalParts::new(is_positive, 38, scale, magnitude);
                    for value in [ColumnValues::Decimal(parts), ColumnValues::Numeric(parts)] {
                        assert_eq!(
                            rendered(&value),
                            reference_text(&value),
                            "scale {scale}, magnitude {magnitude}, positive {is_positive}"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 20_000);
    }

    #[test]
    fn money_and_integer_text_match_the_reference() {
        let mut scaled: Vec<i64> = vec![
            0,
            1,
            -1,
            9_999,
            -9_999,
            10_000,
            -10_000,
            5_000,
            -5_000,
            123_456,
            i64::MAX,
            i64::MIN,
            i64::MIN + 1,
        ];
        let mut x: i64 = 1;
        while let Some(next) = x.checked_mul(7) {
            scaled.extend([x, -x, x - 1, -(x - 1), x + 9_999]);
            x = next;
        }
        for value in scaled {
            let mut values = vec![
                ColumnValues::Money(SqlMoney {
                    lsb_part: value as i32,
                    msb_part: (value >> 32) as i32,
                }),
                ColumnValues::BigInt(value),
            ];
            if let Ok(int_val) = i32::try_from(value) {
                values.extend([
                    ColumnValues::SmallMoney(SqlSmallMoney { int_val }),
                    ColumnValues::Int(int_val),
                ]);
            }
            if let Ok(small) = i16::try_from(value) {
                values.push(ColumnValues::SmallInt(small));
            }
            if let Ok(tiny) = u8::try_from(value) {
                values.push(ColumnValues::TinyInt(tiny));
            }
            for value in values {
                assert_eq!(rendered(&value), reference_text(&value), "{value:?}");
            }
        }
        for value in [
            ColumnValues::SmallMoney(SqlSmallMoney { int_val: i32::MIN }),
            ColumnValues::SmallMoney(SqlSmallMoney { int_val: i32::MAX }),
            ColumnValues::Int(i32::MIN),
            ColumnValues::SmallInt(i16::MIN),
            ColumnValues::Bit(true),
            ColumnValues::Bit(false),
        ] {
            assert_eq!(rendered(&value), reference_text(&value), "{value:?}");
        }
        assert_eq!(
            rendered(&ColumnValues::Money(SqlMoney {
                lsb_part: 0,
                msb_part: i32::MIN,
            })),
            "-922337203685477.5808"
        );
        assert_eq!(
            rendered(&ColumnValues::BigInt(i64::MIN)),
            "-9223372036854775808"
        );
    }

    /// Expected results are msodbcsql's own: each row is one value the probe
    /// rendered through a bound `SQL_C_CHAR` column, at every buffer size
    /// where msodbcsql's answer changes (plus the smallest sizes and the exact
    /// fit).
    #[test]
    fn fit_text_matches_msodbcsql() {
        use TextFit::{Fits as F, OutOfRange as E, Truncated as T};
        // Text, money, and msodbcsql's answer per buffer size.
        type Case = (&'static [u8], bool, &'static [(usize, TextFit<'static>)]);
        #[rustfmt::skip]
        let cases: &[Case] = &[
            (b"12.3400", false, &[(0, E), (1, E), (2, T(b"1")), (3, T(b"12")), (4, T(b"12")), (5, T(b"12.3")), (6, F(b"12.34")), (7, F(b"12.340")), (8, F(b"12.3400"))]),
            (b"123.4567", false, &[(0, E), (1, E), (2, T(b"1")), (3, T(b"12")), (5, T(b"123")), (8, T(b"123.456")), (9, F(b"123.4567"))]),
            (b"-12.3400", false, &[(0, E), (1, E), (2, T(b"-")), (3, T(b"-1")), (5, T(b"-12")), (6, T(b"-12.3")), (7, F(b"-12.34")), (8, F(b"-12.340")), (9, F(b"-12.3400"))]),
            (b".5000", false, &[(0, E), (1, E), (2, T(b"0")), (3, F(b".5")), (5, F(b".500")), (6, F(b".5000"))]),
            (b"-.5000", false, &[(0, E), (1, E), (2, T(b"0")), (3, T(b"0")), (4, F(b"-.5")), (6, F(b"-.500")), (7, F(b"-.5000"))]),
            (b".1234", false, &[(0, E), (1, E), (2, T(b"0")), (3, T(b".1")), (5, T(b".123")), (6, F(b".1234"))]),
            (b"-.1234", false, &[(0, E), (1, E), (2, T(b"0")), (3, T(b"0")), (6, T(b"-.123")), (7, F(b"-.1234"))]),
            (b".0000", false, &[(0, E), (1, E), (2, F(b"0")), (3, F(b".0")), (5, F(b".000")), (6, F(b".0000"))]),
            (b"1234567.0000", false, &[(0, E), (1, E), (2, E), (3, E), (7, E), (8, F(b"1234567")), (9, F(b"1234567")), (12, F(b"1234567.000")), (13, F(b"1234567.0000"))]),
            (b"12345", false, &[(0, E), (1, E), (2, E), (3, E), (5, E), (6, F(b"12345"))]),
            (b"12.5000000000", false, &[(0, E), (1, E), (2, T(b"1")), (3, T(b"12")), (4, T(b"12")), (5, F(b"12.5")), (13, F(b"12.500000000")), (14, F(b"12.5000000000"))]),
            (b"12.3400", true, &[(0, E), (1, E), (2, E), (3, T(b"12")), (4, T(b"12.")), (5, T(b"12.3")), (6, F(b"12.34")), (7, F(b"12.340")), (8, F(b"12.3400"))]),
            (b"-.5000", true, &[(0, E), (1, E), (2, T(b"0")), (3, T(b"0")), (4, F(b"-.5")), (6, F(b"-.500")), (7, F(b"-.5000"))]),
            (b"123.4567", true, &[(0, E), (1, E), (2, E), (3, E), (4, T(b"123")), (5, T(b"123.")), (8, T(b"123.456")), (9, F(b"123.4567"))]),
            (b"-12.3000", true, &[(0, E), (1, E), (2, E), (3, E), (4, T(b"-12")), (5, T(b"-12.")), (6, F(b"-12.3")), (8, F(b"-12.300")), (9, F(b"-12.3000"))]),
            (b"-123.0000", false, &[(0, E), (1, E), (2, E), (3, E), (4, E), (5, F(b"-123")), (6, F(b"-123")), (9, F(b"-123.000")), (10, F(b"-123.0000"))]),
            (b"100.0000", false, &[(0, E), (1, E), (2, E), (3, E), (4, F(b"100")), (5, F(b"100")), (8, F(b"100.000")), (9, F(b"100.0000"))]),
            (b"10.5000", false, &[(0, E), (1, E), (2, T(b"1")), (3, T(b"10")), (4, T(b"10")), (5, F(b"10.5")), (7, F(b"10.500")), (8, F(b"10.5000"))]),
            (b"-.0500", false, &[(0, E), (1, E), (2, T(b"0")), (3, T(b"0")), (4, T(b"-.0")), (5, F(b"-.05")), (6, F(b"-.050")), (7, F(b"-.0500"))]),
            (b".0500", false, &[(0, E), (1, E), (2, T(b"0")), (3, T(b".0")), (4, F(b".05")), (5, F(b".050")), (6, F(b".0500"))]),
            (b".12345", false, &[(0, E), (1, E), (2, T(b"0")), (3, T(b".1")), (6, T(b".1234")), (7, F(b".12345"))]),
            (b"-12345", false, &[(0, E), (1, E), (2, E), (3, E), (6, E), (7, F(b"-12345"))]),
            (b"0", false, &[(0, E), (1, E), (2, F(b"0"))]),
            (b"12345678901234567890123456789012345678", false, &[(0, E), (1, E), (2, E), (3, E), (38, E), (39, F(b"12345678901234567890123456789012345678"))]),
            (b"-1.2345678901234567890123456789012345678", false, &[(0, E), (1, E), (2, T(b"-")), (3, T(b"-1")), (4, T(b"-1")), (40, T(b"-1.234567890123456789012345678901234567")), (41, F(b"-1.2345678901234567890123456789012345678"))]),
            (b"12.0000", true, &[(0, E), (1, E), (2, E), (3, F(b"12")), (4, F(b"12")), (7, F(b"12.000")), (8, F(b"12.0000"))]),
            (b".0000", true, &[(0, E), (1, E), (2, F(b"0")), (3, F(b".0")), (5, F(b".000")), (6, F(b".0000"))]),
            (b"-12.0000", true, &[(0, E), (1, E), (2, E), (3, E), (4, F(b"-12")), (5, F(b"-12")), (8, F(b"-12.000")), (9, F(b"-12.0000"))]),
            (b"-922337203685477.5808", true, &[(0, E), (1, E), (2, E), (3, E), (16, E), (17, T(b"-922337203685477")), (18, T(b"-922337203685477.")), (21, T(b"-922337203685477.580")), (22, F(b"-922337203685477.5808"))]),
            (b".0500", true, &[(0, E), (1, E), (2, T(b"0")), (3, T(b".0")), (4, F(b".05")), (5, F(b".050")), (6, F(b".0500"))]),
            (b".5000", true, &[(0, E), (1, E), (2, T(b"0")), (3, F(b".5")), (5, F(b".500")), (6, F(b".5000"))]),
            (b"-1234567890123", false, &[(0, E), (1, E), (12, E), (13, E), (14, E), (15, F(b"-1234567890123"))]),
            (b"200", false, &[(0, E), (1, E), (2, E), (3, E), (4, F(b"200"))]),
            (b"1", false, &[(0, E), (1, E), (2, F(b"1"))]),
        ];
        let mut checked = 0;
        for (text, money, sizes) in cases {
            for (capacity, expected) in *sizes {
                assert_eq!(
                    &fit_text(text, *money, *capacity),
                    expected,
                    "{} into {capacity}",
                    String::from_utf8_lossy(text)
                );
                checked += 1;
            }
        }
        assert!(checked > 200, "{checked}");
    }
}
