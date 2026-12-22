// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::num::NonZeroU16;

/// An RPC parameter's name.
///
/// Generated positional names (`@P1`, `@P2`, ...) are kept as their number and
/// rendered on the stack only when written, as msodbcsql does
/// (`sqlccmd.cpp` `CRPCSQLSender::SendParamList`): a driver names every
/// parameter of every execute, and a warm `sp_execute` never writes them.
#[doc(hidden)]
#[derive(Clone)]
pub enum ParameterName {
    Text(String),
    /// `@P{n}`.
    Ordinal(NonZeroU16),
}

impl ParameterName {
    /// `@P{ordinal}`, kept as a number when it fits in `u16`.
    pub fn positional(ordinal: usize) -> Self {
        match u16::try_from(ordinal).ok().and_then(NonZeroU16::new) {
            Some(ordinal) => Self::Ordinal(ordinal),
            None => Self::Text(format!("@P{ordinal}")),
        }
    }

    pub(crate) fn render(&self) -> ParameterNameStr<'_> {
        match self {
            Self::Text(text) => ParameterNameStr::Text(text),
            Self::Ordinal(ordinal) => ParameterNameStr::Ordinal(OrdinalName::new(*ordinal)),
        }
    }

    /// Case-insensitive comparison with a name as text, without allocating.
    pub fn eq_ignore_ascii_case(&self, other: &str) -> bool {
        self.render().eq_ignore_ascii_case(other)
    }

    /// Runs `f` on the name as text. Callers comparing one name against many
    /// render an ordinal once here instead of once per comparison.
    pub fn with_str<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        f(&self.render())
    }

    /// The ordinal `text` names when it is `@P{n}` (any case of `P`, no
    /// leading zeros), so a search can compare ordinals as integers.
    pub(crate) fn parse_ordinal(text: &str) -> Option<NonZeroU16> {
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

    pub fn into_string(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Ordinal(ordinal) => OrdinalName::new(ordinal).to_string(),
        }
    }
}

/// Text equality, so a positional name equals the same name supplied as text.
impl PartialEq for ParameterName {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ordinal(left), Self::Ordinal(right)) => left == right,
            _ => *self.render() == *other.render(),
        }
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
pub(crate) struct OrdinalName {
    bytes: [u8; 7],
    len: u8,
}

impl OrdinalName {
    fn new(ordinal: NonZeroU16) -> Self {
        let mut digits = [0u8; 5];
        let mut start = digits.len();
        let mut rest = ordinal.get();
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

impl std::ops::Deref for OrdinalName {
    type Target = str;

    fn deref(&self) -> &str {
        // Only ASCII `@`, `P` and digits are ever written.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or_default()
    }
}

/// A [`ParameterName`] as text, borrowed or rendered on the stack.
pub(crate) enum ParameterNameStr<'a> {
    Text(&'a str),
    Ordinal(OrdinalName),
}

impl std::ops::Deref for ParameterNameStr<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Ordinal(name) => name,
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

    #[test]
    fn positional_names_render_and_compare_as_text() {
        for (ordinal, text) in [
            (1, "@P1"),
            (9, "@P9"),
            (10, "@P10"),
            (99, "@P99"),
            (100, "@P100"),
            (2100, "@P2100"),
            (65_535, "@P65535"),
            (65_536, "@P65536"),
        ] {
            let name = ParameterName::positional(ordinal);
            assert_eq!(matches!(name, ParameterName::Ordinal(_)), ordinal <= 65_535);
            assert_eq!(format!("{name:?}"), format!("{text:?}"));
            // A mismatch here would silently switch prepared values from
            // ordinal to named binding.
            assert_eq!(name, ParameterName::Text(text.to_string()));
            assert_ne!(name, ParameterName::Text(text.to_lowercase()));
            assert_eq!(name.into_string(), text);
        }
        assert_ne!(ParameterName::positional(1), ParameterName::positional(10));
    }

    #[test]
    fn parse_ordinal_accepts_exactly_the_rendered_names() {
        for ordinal in 1..=u16::MAX {
            let name = ParameterName::positional(usize::from(ordinal));
            let parsed = name.with_str(ParameterName::parse_ordinal);
            assert_eq!(parsed.map(|n| n.get()), Some(ordinal));
        }
        assert_eq!(
            ParameterName::parse_ordinal("@p7").map(|n| n.get()),
            Some(7)
        );
        for text in [
            "@P0", "@P01", "@P65536", "@P", "P1", "@Q1", "@P1 ", "@P+1", "",
        ] {
            assert_eq!(ParameterName::parse_ordinal(text), None, "{text:?}");
        }
    }
}
