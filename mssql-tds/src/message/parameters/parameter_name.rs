// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::num::NonZeroU16;

use crate::core::TdsResult;
use crate::error::Error;

/// An RPC parameter's name, as declared in the `@params` string and sent with
/// its value.
///
/// A name takes one of two forms:
///
/// - [`Text`](Self::Text): any name the caller chooses, such as `@id` or a
///   stored procedure's own parameter name. Use this when the name must match
///   something the server already knows: a procedure argument, or a variable
///   in SQL text the caller wrote. Build it with `"@id".into()`.
/// - [`Numbered`](Self::Numbered): the generated name `@P{n}`, for drivers
///   that rewrite `?` markers into `@P1`, `@P2`, ... Build it with
///   [`ParameterName::numbered`]. It holds only the number and is rendered on
///   the stack when written, as msodbcsql does (`sqlccmd.cpp`
///   `CRPCSQLSender::SendParamList`), so naming every parameter of every
///   execute allocates nothing and a warm `sp_execute` never renders it.
///
/// The number in `@P{n}` is the name's own number, not the parameter's RPC
/// position (`ReturnValue::param_ordinal`), which also counts the wrapper
/// procedure's arguments.
///
/// Names compare as text, so `ParameterName::numbered(1)?` equals
/// `"@P1".into()`.
#[derive(Clone)]
#[non_exhaustive]
pub enum ParameterName {
    /// A caller-chosen name, including its leading `@`, sent as given.
    Text(String),
    /// The generated name `@P{n}`, kept as `n` until written.
    Numbered(NonZeroU16),
}

impl From<String> for ParameterName {
    fn from(name: String) -> Self {
        Self::Text(name)
    }
}

impl From<&str> for ParameterName {
    fn from(name: &str) -> Self {
        Self::Text(name.to_owned())
    }
}

impl ParameterName {
    /// The generated name `@P{number}`.
    ///
    /// # Errors
    ///
    /// [`Error::UsageError`] when `number` is outside `1..=65535`. SQL Server
    /// accepts at most 2,100 parameters per request ("Maximum capacity
    /// specifications for SQL Server"), so a request the server accepts never
    /// needs one.
    pub fn numbered(number: usize) -> TdsResult<Self> {
        u16::try_from(number)
            .ok()
            .and_then(NonZeroU16::new)
            .map(Self::Numbered)
            .ok_or_else(|| {
                Error::UsageError(format!(
                    "Parameter number {number} is outside the supported range 1..=65535."
                ))
            })
    }

    pub(crate) fn render(&self) -> ParameterNameStr<'_> {
        match self {
            Self::Text(text) => ParameterNameStr::Text(text),
            Self::Numbered(number) => ParameterNameStr::Numbered(NumberedName::new(*number)),
        }
    }

    /// Runs `f` on the name as text. Callers comparing one name against many
    /// render a numbered name once here instead of once per comparison.
    pub fn with_str<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        f(&self.render())
    }

    /// The number in `text` when it is `@P{n}` (any case of `P`, no leading
    /// zeros), so a search can compare numbered names as integers.
    pub(crate) fn parse_numbered(text: &str) -> Option<NonZeroU16> {
        let digits = text.strip_prefix('@')?.strip_prefix(['P', 'p'])?;
        if digits.is_empty()
            || digits.len() > 5
            || digits.starts_with('0')
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        digits.parse::<u16>().ok().and_then(NonZeroU16::new)
    }

    /// The name as an owned `String`, rendering a numbered name.
    pub fn into_string(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Numbered(number) => NumberedName::new(number).to_string(),
        }
    }
}

/// Text equality, so a numbered name equals the same name supplied as text.
impl PartialEq for ParameterName {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Numbered(left), Self::Numbered(right)) => left == right,
            _ => *self.render() == *other.render(),
        }
    }
}

impl Eq for ParameterName {}

impl PartialEq<str> for ParameterName {
    fn eq(&self, other: &str) -> bool {
        *self.render() == *other
    }
}

impl PartialEq<&str> for ParameterName {
    fn eq(&self, other: &&str) -> bool {
        *self.render() == **other
    }
}

impl PartialEq<ParameterName> for str {
    fn eq(&self, other: &ParameterName) -> bool {
        other == self
    }
}

impl PartialEq<ParameterName> for &str {
    fn eq(&self, other: &ParameterName) -> bool {
        other == *self
    }
}

impl std::fmt::Debug for ParameterName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.render(), f)
    }
}

impl std::fmt::Display for ParameterName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render())
    }
}

/// `@P` and up to five digits: `u16::MAX` is `@P65535`.
#[derive(Clone, Copy)]
pub(crate) struct NumberedName {
    bytes: [u8; 7],
    len: u8,
}

impl NumberedName {
    fn new(number: NonZeroU16) -> Self {
        let mut digits = [0u8; 5];
        let mut start = digits.len();
        let mut rest = number.get();
        loop {
            start -= 1;
            digits[start] = b'0' + (rest % 10) as u8;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        let mut bytes = [0u8; 7];
        bytes[..2].copy_from_slice(b"@P");
        let len = 2 + digits.len() - start;
        bytes[2..len].copy_from_slice(&digits[start..]);
        Self {
            bytes,
            len: len as u8,
        }
    }
}

impl std::ops::Deref for NumberedName {
    type Target = str;

    fn deref(&self) -> &str {
        // Only ASCII `@`, `P` and digits are ever written.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or_default()
    }
}

/// A [`ParameterName`] as text, borrowed or rendered on the stack.
pub(crate) enum ParameterNameStr<'a> {
    Text(&'a str),
    Numbered(NumberedName),
}

impl std::ops::Deref for ParameterNameStr<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Numbered(name) => name,
        }
    }
}

impl std::fmt::Display for ParameterNameStr<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

#[cfg(test)]
mod tests {
    use super::ParameterName;
    use crate::error::Error;

    #[test]
    fn numbered_names_render_and_compare_as_text() {
        for (number, text) in [
            (1, "@P1"),
            (9, "@P9"),
            (10, "@P10"),
            (99, "@P99"),
            (100, "@P100"),
            (999, "@P999"),
            (1000, "@P1000"),
            (2100, "@P2100"),
            (9999, "@P9999"),
            (10_000, "@P10000"),
            (65_535, "@P65535"),
        ] {
            let name = ParameterName::numbered(number).unwrap();
            assert!(matches!(name, ParameterName::Numbered(_)));
            assert_eq!(format!("{name:?}"), format!("{text:?}"));
            // A mismatch here would silently switch prepared values from
            // ordinal to named binding.
            assert_eq!(name, ParameterName::Text(text.to_string()));
            assert_ne!(name, ParameterName::Text(text.to_lowercase()));
            assert_eq!(name, text);
            assert_eq!(text, name);
            assert_ne!(name, text.to_lowercase().as_str());
            assert_ne!(text.to_lowercase().as_str(), name);
            assert_eq!(name.into_string(), text);
        }
        assert_ne!(
            ParameterName::numbered(1).unwrap(),
            ParameterName::numbered(10).unwrap()
        );
    }

    #[test]
    fn numbered_outside_u16_range_is_a_usage_error() {
        for number in [0, 65_536, usize::MAX] {
            assert!(
                matches!(ParameterName::numbered(number), Err(Error::UsageError(_))),
                "{number}"
            );
        }
    }

    #[test]
    fn parse_numbered_accepts_exactly_the_rendered_names() {
        for number in 1..=u16::MAX {
            let name = ParameterName::numbered(usize::from(number)).unwrap();
            let parsed = name.with_str(ParameterName::parse_numbered);
            assert_eq!(parsed.map(|n| n.get()), Some(number));
        }
        assert_eq!(
            ParameterName::parse_numbered("@p7").map(|n| n.get()),
            Some(7)
        );
        for text in [
            "@P0", "@P01", "@P65536", "@P", "P1", "@Q1", "@P1 ", "@P+1", "",
        ] {
            assert_eq!(ParameterName::parse_numbered(text), None, "{text:?}");
        }
    }
}
