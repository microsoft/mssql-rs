// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Command lines the user is shown, to paste into the shell they use.

use super::error::HintExample;
use crate::i18n::tr;

/// The shells a command line is written for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// sh, bash, zsh: single quotes keep everything as it is.
    Posix,
    /// cmd and PowerShell, which agree on a double-quoted word only while
    /// nothing in it means anything to either.
    Windows,
}

impl Dialect {
    pub const HERE: Self = if cfg!(windows) {
        Self::Windows
    } else {
        Self::Posix
    };
}

/// A command line that is shown to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandLine {
    text: String,
    dialect: Dialect,
    powershell_only: bool,
}

impl CommandLine {
    pub fn new(program: &str) -> Self {
        Self::for_dialect(program, Dialect::HERE)
    }

    pub fn for_dialect(program: &str, dialect: Dialect) -> Self {
        Self {
            text: program.to_string(),
            dialect,
            powershell_only: false,
        }
    }

    /// The line for `words`, the program first and then what it is given,
    /// which is quoted as values are.
    ///
    /// # Panics
    ///
    /// When there are no words.
    pub fn from_words(words: &[String]) -> Self {
        let (program, arguments) = words.split_first().expect("a command has a program");
        arguments
            .iter()
            .fold(Self::new(program), |line, argument| line.value(argument))
    }

    /// Adds `word`, which is written as it is: a flag or a verb.
    #[must_use]
    pub fn word(mut self, word: &str) -> Self {
        self.text.push(' ');
        self.text.push_str(word);
        self
    }

    /// Adds `value`, quoted for the shell so that it reaches the program as
    /// it is.
    #[must_use]
    pub fn value(mut self, value: &str) -> Self {
        let (quoted, powershell_only) = quote(value, self.dialect);
        self.text.push(' ');
        self.text.push_str(&quoted);
        self.powershell_only |= powershell_only;
        self
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether the line is right for PowerShell and not for cmd.
    pub fn powershell_only(&self) -> bool {
        self.powershell_only
    }

    /// `sentence`, saying which shell it is for when that matters.
    pub fn introduced_by(&self, sentence: String) -> String {
        if self.powershell_only {
            tr("modern.hint.powershell_only", &[("hint", &sentence)])
        } else {
            sentence
        }
    }

    /// A step the user can take, with this line as its command.
    pub fn example(&self, description: String) -> HintExample {
        HintExample::new(self.introduced_by(description), self.text.clone())
    }
}

/// What cmd or PowerShell expands, or reads as other than a word, inside
/// double quotes. A value with one of them is not written for both shells.
const WINDOWS_SPECIAL: [char; 10] = ['%', '$', '`', '"', '^', '&', '|', '<', '>', '!'];

/// `text` as one word of a command line, and whether the word is right only
/// in PowerShell. Left as it is when nothing in it means anything to the
/// shell.
fn quote(text: &str, dialect: Dialect) -> (String, bool) {
    let safe = match dialect {
        Dialect::Posix => "_@%+=:,./-",
        Dialect::Windows => "_@+=:,./\\~-",
    };
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || safe.contains(c))
    {
        return (text.to_string(), false);
    }
    match dialect {
        // Inside single quotes nothing is special, but the quote itself.
        Dialect::Posix => (format!("'{}'", text.replace('\'', "'\\''")), false),
        // A trailing backslash would escape the closing double quote.
        Dialect::Windows if text.contains(WINDOWS_SPECIAL) || text.ends_with('\\') => {
            (powershell_single_quoted(text), true)
        }
        Dialect::Windows => (format!("\"{text}\""), false),
    }
}

/// PowerShell's single quotes keep everything as it is, but a quote, which
/// is written twice. PowerShell takes the typographic single quotes for
/// quotes too.
fn powershell_single_quoted(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for c in text.chars() {
        quoted.push(c);
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows(text: &str) -> (String, bool) {
        quote(text, Dialect::Windows)
    }

    #[test]
    fn a_word_nothing_means_anything_in_is_left_alone() {
        assert_eq!(
            quote("127.0.0.1,1433", Dialect::Posix),
            ("127.0.0.1,1433".into(), false)
        );
        assert_eq!(
            windows("C:\\Users\\me\\sqlconfig"),
            ("C:\\Users\\me\\sqlconfig".into(), false)
        );
    }

    #[test]
    fn a_posix_word_with_anything_special_is_single_quoted() {
        assert_eq!(quote("a b", Dialect::Posix), ("'a b'".into(), false));
        assert_eq!(
            quote("it's $HOME", Dialect::Posix),
            (r"'it'\''s $HOME'".into(), false)
        );
        assert_eq!(quote("", Dialect::Posix), ("''".into(), false));
    }

    #[test]
    fn a_windows_word_that_only_needs_quotes_is_double_quoted_for_both_shells() {
        assert_eq!(
            windows(r"C:\Program Files\sqlcmd\config"),
            (r#""C:\Program Files\sqlcmd\config""#.into(), false)
        );
        assert_eq!(
            windows("it's (fine) #1;{2}"),
            (r#""it's (fine) #1;{2}""#.into(), false)
        );
        assert_eq!(windows(""), ("\"\"".into(), false));
    }

    #[test]
    fn a_windows_word_either_shell_would_expand_is_written_for_powershell_alone() {
        for text in [
            "%USERPROFILE%",
            "$env:USERNAME",
            "a`b",
            "say \"hi\"",
            "a^b",
            "a&b",
            "a|b",
            "a<b",
            "a>b",
            "wow!",
        ] {
            let (quoted, powershell_only) = windows(text);
            assert!(powershell_only, "{text}");
            assert_eq!(quoted, format!("'{text}'"), "{text}");
        }
    }

    #[test]
    fn single_quotes_in_a_powershell_word_are_doubled() {
        assert_eq!(windows("it's 100%"), ("'it''s 100%'".into(), true));
        // PowerShell takes the typographic single quotes for quotes.
        assert_eq!(
            windows("it\u{2019}s 50%"),
            ("'it\u{2019}\u{2019}s 50%'".into(), true)
        );
    }

    #[test]
    fn a_trailing_backslash_does_not_escape_the_closing_quote() {
        assert_eq!(windows(r"C:\my dir\"), (r"'C:\my dir\'".into(), true));
    }

    #[test]
    fn nothing_on_posix_is_powershell_only() {
        let line = CommandLine::for_dialect("sqlcmd", Dialect::Posix)
            .word("-U")
            .value("%a$b");
        assert_eq!(line.text(), "sqlcmd -U '%a$b'");
        assert!(!line.powershell_only());
    }

    #[test]
    fn a_line_with_a_powershell_word_says_so_in_the_hint() {
        let line = CommandLine::for_dialect("sqlcmd", Dialect::Windows)
            .word("-S")
            .value("127.0.0.1,1433")
            .word("--sqlconfig")
            .value(r"C:\data\50%\sqlconfig");
        assert_eq!(
            line.text(),
            r"sqlcmd -S 127.0.0.1,1433 --sqlconfig 'C:\data\50%\sqlconfig'"
        );
        let example = line.example("To remove the context".to_string());
        assert_eq!(example.description, "To remove the context (PowerShell)");
        assert_eq!(example.command, line.text());

        let plain = CommandLine::for_dialect("sqlcmd", Dialect::Windows).word("delete");
        assert_eq!(
            plain.example("To remove".to_string()).description,
            "To remove"
        );
    }
}
