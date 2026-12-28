// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What the modern commands print, at the verbosity the user chose.

use std::io::{self, Write};

use super::error::{HintExample, Hints};

/// How much to print: 0 errors only, 1 warnings, 2 information (the default),
/// 3 debugging, 4 tracing. Above 2 every line says what kind it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Verbosity(pub i32);

impl Verbosity {
    pub const WARN: Self = Self(1);
    pub const INFO: Self = Self(2);
    pub const DEBUG: Self = Self(3);
    pub const TRACE: Self = Self(4);
}

impl Default for Verbosity {
    fn default() -> Self {
        Self::INFO
    }
}

/// The messages of a command, in order, on one writer.
pub struct Output {
    verbosity: Verbosity,
    writer: Box<dyn Write>,
}

impl Output {
    pub fn new(verbosity: Verbosity, writer: impl Write + 'static) -> Self {
        Self {
            verbosity,
            writer: Box::new(writer),
        }
    }

    pub fn stdout(verbosity: Verbosity) -> Self {
        Self::new(verbosity, io::stdout())
    }

    pub fn verbosity(&self) -> Verbosity {
        self.verbosity
    }

    pub fn info(&mut self, message: &str) {
        if self.verbosity >= Verbosity::INFO {
            self.print("INFO:  ", message);
        }
    }

    pub fn warn(&mut self, message: &str) {
        if self.verbosity >= Verbosity::WARN {
            self.print("WARN:  ", message);
        }
    }

    /// A line of what a command is for, such as the tags `get-tags` lists:
    /// printed whatever the verbosity.
    pub fn line(&mut self, text: &str) {
        let _ = self
            .writer
            .write_all(mask_secrets(&ensure_end_of_line(text)).as_bytes());
        let _ = self.writer.flush();
    }

    /// `message`, then the commands that go on from it.
    pub fn info_with_examples(&mut self, message: &str, examples: &[HintExample]) {
        if self.verbosity >= Verbosity::INFO {
            self.info(message);
            self.show_examples(examples);
        }
    }

    /// The advice an error comes with, printed before the error itself.
    pub fn show_hints(&mut self, hints: &Hints) {
        match hints {
            Hints::None => {}
            Hints::Suggestions(suggestions) => self.show_suggestions(suggestions),
            Hints::Examples(examples) => self.show_examples(examples),
        }
    }

    fn show_examples(&mut self, examples: &[HintExample]) {
        let widest = examples
            .iter()
            .map(|example| example.description.chars().count())
            .max()
            .unwrap_or(0);
        let lines: Vec<String> = examples
            .iter()
            .map(|example| {
                let padding = widest - example.description.chars().count();
                format!(
                    "{}: {}{}",
                    example.description,
                    " ".repeat(padding),
                    example.command
                )
            })
            .collect();
        self.show_suggestions(&lines);
    }

    fn show_suggestions(&mut self, suggestions: &[String]) {
        if suggestions.is_empty() || self.verbosity < Verbosity::INFO {
            return;
        }
        self.info("\nHINT:");
        for (index, suggestion) in suggestions.iter().enumerate() {
            self.info(&format!("  {}. {suggestion}", index + 1));
        }
        self.info("");
    }

    fn print(&mut self, debug_prefix: &str, message: &str) {
        let mut line = ensure_end_of_line(message);
        if self.verbosity >= Verbosity::DEBUG {
            line.insert_str(0, debug_prefix);
        }
        // A closed stdout leaves nowhere to report to.
        let _ = self.writer.write_all(mask_secrets(&line).as_bytes());
        let _ = self.writer.flush();
    }
}

fn ensure_end_of_line(message: &str) -> String {
    if message.ends_with('\n') {
        message.to_string()
    } else {
        format!("{message}\n")
    }
}

/// Hides the secrets in the text that commands print when they show the
/// statements they run: what follows `PASSWORD` or `PWD` and `=` or `:`, which is
/// a quoted literal (`'...'`, `N'...'` or `"..."`, in whole, with a doubled
/// quote inside it) or, after `=`, an ODBC value in braces (`{...}`, in whole,
/// with a doubled `}` inside it) or a word up to a `;` or a space, as in a
/// connection string.
pub fn mask_secrets(text: &str) -> String {
    // ASCII uppercasing keeps every byte offset, so matches map back onto `text`.
    let upper = text.to_ascii_uppercase();
    let mut masked = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at < upper.len() {
        let keyword = ["PASSWORD", "PWD"]
            .into_iter()
            .find(|keyword| upper.as_bytes()[at..].starts_with(keyword.as_bytes()));
        let Some(keyword) = keyword else {
            at += 1;
            continue;
        };
        let Some((start, end)) = secret_span(text, at + keyword.len()) else {
            at += keyword.len();
            continue;
        };
        masked.push_str(&text[copied..start]);
        masked.push_str("********");
        copied = end;
        at = end.max(at + keyword.len());
    }
    masked.push_str(&text[copied..]);
    masked
}

/// The start and the end of the secret that follows a keyword that ends at
/// `from`, or `None` when none does.
fn secret_span(text: &str, from: usize) -> Option<(usize, usize)> {
    // A key written in quotes, as in JSON, closes its quote first.
    let rest = text[from..]
        .strip_prefix('"')
        .unwrap_or(&text[from..])
        .trim_start();
    let separator = rest.chars().next().filter(|c| matches!(c, '=' | ':'))?;
    let after = rest[1..].trim_start();
    let value = text.len() - after.len();
    let literal = after.strip_prefix(['N', 'n']).unwrap_or(after);
    if let Some(quote) = literal.chars().next().filter(|c| matches!(c, '\'' | '"')) {
        let start = text.len() - literal.len() + 1;
        return Some((start, literal_end(text, start, quote as u8)));
    }
    // Without quotes a word is a secret only after `=`: `password: ` is
    // often what is said about one.
    if separator != '=' {
        return None;
    }
    // An ODBC value in braces holds `;` and spaces; `}}` is a `}` inside it.
    if after.starts_with('{') {
        let start = value + 1;
        return Some((start, brace_end(text, start)));
    }
    let length = after
        .find(|c: char| c == ';' || c.is_whitespace())
        .unwrap_or(after.len());
    (length > 0).then_some((value, value + length))
}

/// The offset of the `}` that closes the braced value opened before `from`, or
/// the end of the text when it is never closed. A doubled `}` stays inside.
fn brace_end(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = from;
    while index < bytes.len() {
        if bytes[index] == b'}' {
            if bytes.get(index + 1) == Some(&b'}') {
                index += 2;
                continue;
            }
            return index;
        }
        index += 1;
    }
    bytes.len()
}

/// The offset of the quote that closes the literal opened before `from`, or
/// the end of the text when it is never closed. A doubled quote stays inside,
/// and so does any byte that follows a backslash in a `"` literal (as in JSON,
/// where `\"` is a quote in the value); a `'` literal is SQL and has no escapes.
fn literal_end(text: &str, from: usize, quote: u8) -> usize {
    let bytes = text.as_bytes();
    let mut index = from;
    while index < bytes.len() {
        if quote == b'"' && bytes[index] == b'\\' {
            index += 2;
            continue;
        }
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return index;
        }
        index += 1;
    }
    bytes.len()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// A writer that keeps what it was given for the test to read.
    #[derive(Clone, Default)]
    pub(crate) struct Captured(Rc<RefCell<Vec<u8>>>);

    impl Captured {
        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.0.borrow().clone()).unwrap()
        }
    }

    impl Write for Captured {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn output(verbosity: Verbosity) -> (Output, Captured) {
        let captured = Captured::default();
        (Output::new(verbosity, captured.clone()), captured)
    }

    #[test]
    fn info_ends_the_line_once() {
        let (mut out, captured) = output(Verbosity::INFO);
        out.info("one");
        out.info("two\n");
        assert_eq!(captured.text(), "one\ntwo\n");
    }

    #[test]
    fn verbosity_decides_what_is_printed() {
        let (mut out, captured) = output(Verbosity(0));
        out.info("info");
        out.warn("warn");
        assert_eq!(captured.text(), "");

        let (mut out, captured) = output(Verbosity::WARN);
        out.info("info");
        out.warn("warn");
        assert_eq!(captured.text(), "warn\n");
    }

    #[test]
    fn debug_verbosity_labels_each_line() {
        let (mut out, captured) = output(Verbosity::DEBUG);
        out.info("started");
        out.warn("careful");
        assert_eq!(captured.text(), "INFO:  started\nWARN:  careful\n");
    }

    #[test]
    fn suggestions_are_numbered_under_a_heading() {
        let (mut out, captured) = output(Verbosity::INFO);
        out.show_hints(&Hints::Suggestions(vec!["first".into(), "second".into()]));
        assert_eq!(captured.text(), "\nHINT:\n  1. first\n  2. second\n\n");
    }

    #[test]
    fn examples_line_their_commands_up() {
        let (mut out, captured) = output(Verbosity::INFO);
        out.show_hints(&Hints::Examples(vec![
            HintExample::new("Run a query", "sqlcmd query"),
            HintExample::new("Remove", "sqlcmd delete"),
        ]));
        assert_eq!(
            captured.text(),
            "\nHINT:\n  1. Run a query: sqlcmd query\n  2. Remove:      sqlcmd delete\n\n"
        );
    }

    #[test]
    fn no_hints_print_nothing() {
        let (mut out, captured) = output(Verbosity::INFO);
        out.show_hints(&Hints::None);
        out.show_hints(&Hints::Suggestions(vec![]));
        assert_eq!(captured.text(), "");
    }

    #[test]
    fn a_message_with_examples_comes_before_them() {
        let (mut out, captured) = output(Verbosity::INFO);
        out.info_with_examples("Ready", &[HintExample::new("Remove", "sqlcmd delete")]);
        assert_eq!(
            captured.text(),
            "Ready\n\nHINT:\n  1. Remove: sqlcmd delete\n\n"
        );
    }

    #[test]
    fn passwords_in_statements_are_masked() {
        let sql = "CREATE LOGIN [u]\nWITH PASSWORD=N'hunter2',\nDEFAULT_DATABASE=[master]";
        assert_eq!(
            mask_secrets(sql),
            "CREATE LOGIN [u]\nWITH PASSWORD=N'********',\nDEFAULT_DATABASE=[master]"
        );
        assert_eq!(
            mask_secrets("ALTER LOGIN [sa] WITH PASSWORD = N'hunter2';"),
            "ALTER LOGIN [sa] WITH PASSWORD = N'********';"
        );
    }

    #[test]
    fn a_password_literal_is_masked_whole() {
        assert_eq!(
            mask_secrets("WITH PASSWORD = N'it''s'' a ''secret', DEFAULT_LANGUAGE = N'us_english'"),
            "WITH PASSWORD = N'********', DEFAULT_LANGUAGE = N'us_english'"
        );
        assert_eq!(
            mask_secrets("WITH PASSWORD='a''', CHECK_POLICY=OFF, NAME='keep'"),
            "WITH PASSWORD='********', CHECK_POLICY=OFF, NAME='keep'"
        );
        assert_eq!(
            mask_secrets("with password = N'one\ntwo', x"),
            "with password = N'********', x"
        );
        assert_eq!(
            mask_secrets("PASSWORD = N'first' OLD_PASSWORD = N'second'"),
            "PASSWORD = N'********' OLD_PASSWORD = N'********'"
        );
    }

    #[test]
    fn an_unclosed_password_literal_is_masked_to_the_end() {
        assert_eq!(
            mask_secrets("WITH PASSWORD = N'start of\nsecret"),
            "WITH PASSWORD = N'********"
        );
    }

    #[test]
    fn a_backslash_escapes_the_next_byte_in_a_double_quoted_literal() {
        assert_eq!(
            mask_secrets(r#"{"password":"ab\"cd","user":"sa"}"#),
            r#"{"password":"********","user":"sa"}"#
        );
        assert_eq!(
            mask_secrets(r#"{"password": "a\\", "user": "sa"}"#),
            r#"{"password": "********", "user": "sa"}"#
        );
        assert_eq!(
            mask_secrets(r#"{"password":"é\é\"x","k":1}"#),
            r#"{"password":"********","k":1}"#
        );
        // An escape with nothing after it leaves the literal unclosed.
        assert_eq!(mask_secrets(r#"pwd="abc\"#), r#"pwd="********"#);
    }

    #[test]
    fn a_backslash_in_a_single_quoted_literal_is_plain() {
        assert_eq!(
            mask_secrets(r"WITH PASSWORD = N'a\', DEFAULT_LANGUAGE = N'us_english'"),
            r"WITH PASSWORD = N'********', DEFAULT_LANGUAGE = N'us_english'"
        );
    }

    #[test]
    fn a_braced_odbc_value_is_masked_whole() {
        assert_eq!(
            mask_secrets("Server=s;PWD={first;remaining};UID=sa"),
            "Server=s;PWD={********};UID=sa"
        );
        assert_eq!(mask_secrets("PWD = {a b=c} ;x"), "PWD = {********} ;x");
        // `}}` is a `}` inside the value.
        assert_eq!(
            mask_secrets("PWD={a}}b;c}}};UID=sa"),
            "PWD={********};UID=sa"
        );
        assert_eq!(mask_secrets("pwd={}};x}"), "pwd={********}");
        // An unterminated value is masked to the end.
        assert_eq!(
            mask_secrets("UID=sa;PWD={first;remaining"),
            "UID=sa;PWD={********"
        );
        assert_eq!(mask_secrets("PWD={a}}"), "PWD={********");
        assert_eq!(
            mask_secrets("名前;PWD={pässwörd;密码};x"),
            "名前;PWD={********};x"
        );
    }

    #[test]
    fn other_forms_of_a_password_are_masked_too() {
        assert_eq!(
            mask_secrets("Server=s;UID=u;PWD=hunter2;Encrypt=yes"),
            "Server=s;UID=u;PWD=********;Encrypt=yes"
        );
        assert_eq!(
            mask_secrets("pwd = \"a b\"\"c\" next"),
            "pwd = \"********\" next"
        );
        assert_eq!(
            mask_secrets("{\"password\": \"hunter2\", \"user\": \"sa\"}"),
            "{\"password\": \"********\", \"user\": \"sa\"}"
        );
        assert_eq!(
            mask_secrets("ALTER LOGIN x WITH PASSWORD = N'a' OLD_PASSWORD = N'b'"),
            "ALTER LOGIN x WITH PASSWORD = N'********' OLD_PASSWORD = N'********'"
        );
        // Prose about a password, and a word that only contains the keyword.
        for text in [
            "password: needed",
            "PWDCOMPARE(x)",
            "the PWD is",
            "PASSWORD =",
        ] {
            assert_eq!(mask_secrets(text), text);
        }
    }

    #[test]
    fn text_in_any_script_is_left_alone_and_never_panics() {
        for text in [
            "Ünïcode",
            "데이터베이스를 만들었습니다",
            "データベース、パスワード",
            "数据库的密码",
            "rocket 🚀 done\nnext 🚀",
            "é",
        ] {
            assert_eq!(mask_secrets(text), text);
        }
    }

    #[test]
    fn secrets_are_masked_among_text_that_is_not_ascii() {
        assert_eq!(mask_secrets("Ünï PWD=secret; ü"), "Ünï PWD=********; ü");
        assert_eq!(
            mask_secrets("名前 WITH PASSWORD = N'pässwörd-密码🚀', DEFAULT_DATABASE=[데이터]"),
            "名前 WITH PASSWORD = N'********', DEFAULT_DATABASE=[데이터]"
        );
        // An unquoted value of any script is masked to its end.
        assert_eq!(mask_secrets("pwd=пароль;x"), "pwd=********;x");
        assert_eq!(mask_secrets("🚀PASSWORD='a'🚀"), "🚀PASSWORD='********'🚀");
    }

    #[test]
    fn text_without_a_password_is_left_alone() {
        let text = "SELECT 'a' AS PASSWORDLESS\nRESTORE DATABASE [x]";
        assert_eq!(mask_secrets(text), text);
    }

    #[test]
    fn output_masks_what_it_prints() {
        let (mut out, captured) = output(Verbosity::INFO);
        out.info("WITH PASSWORD=N'hunter2'");
        assert_eq!(captured.text(), "WITH PASSWORD=N'********'\n");
    }
}
