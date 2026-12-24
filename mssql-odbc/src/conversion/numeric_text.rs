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
}
