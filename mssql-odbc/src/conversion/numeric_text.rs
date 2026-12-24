// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Character rendering of the exact numeric types — `decimal`, `numeric`,
//! `money` and `smallmoney` — into a stack buffer, so a bound fetch can deliver
//! them without the `String` that `column_value_to_text` builds per value.

use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::datatypes::decoder::{DECIMAL_STR_LEN, DecimalParts};

use super::fetch_convert::money_scaled;

/// An exact numeric value, reduced to what its text depends on.
#[derive(Clone, Copy)]
pub(crate) enum ExactNumeric {
    Decimal(DecimalParts),
    /// `money` or `smallmoney`, as an integer scaled by 10^4.
    Money(i64),
}

impl ExactNumeric {
    pub(crate) fn from_value(value: &ColumnValues) -> Option<Self> {
        match value {
            ColumnValues::Decimal(parts) | ColumnValues::Numeric(parts) => {
                Some(Self::Decimal(*parts))
            }
            ColumnValues::Money(m) => Some(Self::Money(money_scaled(m.lsb_part, m.msb_part))),
            ColumnValues::SmallMoney(m) => Some(Self::Money(i64::from(m.int_val))),
            _ => None,
        }
    }

    /// Renders the same ASCII text `column_value_to_text` returns, sub-one
    /// leading zero dropped (`.5000`, `-.5000`), as a suffix of `buf`.
    pub(crate) fn render(self, buf: &mut [u8; DECIMAL_STR_LEN]) -> &[u8] {
        let parts = match self {
            Self::Decimal(parts) => parts,
            // Scale 4 renders exactly what `money_scaled_to_string` does, and
            // `unsigned_abs` keeps `i64::MIN` representable.
            Self::Money(scaled) => {
                DecimalParts::new(scaled >= 0, 19, 4, u128::from(scaled.unsigned_abs()))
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

/// How an exact numeric's text fits a character buffer.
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
/// characters including the terminator, the way msodbcsql converts `decimal`,
/// `numeric`, `money` and `smallmoney` to `SQL_C_CHAR` and `SQL_C_WCHAR`.
///
/// Source: `ConvertToChar` and `SizeToFit` in `odbc/sqlccnvt.cpp`. The rules
/// below are measured rather than read from it — the release does not match
/// the `master` source on when `decimal` reports `22003` — against msodbcsql
/// 18.7.1.1 (`SQL_DRIVER_VER` `18.07.0001`) for bound columns, procedure
/// output parameters and `SQLGetData` at buffer sizes up to 41 characters:
///
/// - A buffer of at most one character is `22003`.
/// - A value that does not fit first loses trailing fractional zeros, only as
///   many as it must, then a trailing decimal point. If it fits then, that is
///   success, not a truncation.
/// - Otherwise `22003` when the integer digits cannot fit: for money, when the
///   characters before the point (sign included) outnumber the buffer; for
///   decimal, when nothing but integer digits is left.
/// - Otherwise a truncated prefix and `01004`, with the full length reported.
///   A decimal's prefix does not end in a decimal point; money's may.
/// - A sub-one value in a buffer of two characters (three when negative) is
///   delivered as `0`.
///
/// `SQL_C_WCHAR` applies the same rules in UTF-16 units, except that msodbcsql
/// returns a decimal whose integer digits do not fit there as success with the
/// digits cut off; this driver reports `22003` as for `SQL_C_CHAR` (parity
/// deviation 57).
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

#[cfg(test)]
mod tests {
    use super::*;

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
