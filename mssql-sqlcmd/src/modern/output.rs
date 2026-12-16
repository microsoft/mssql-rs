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

/// Hides what a T-SQL `PASSWORD = N'...'` line quotes, which commands print
/// when they show the statements they run.
pub fn mask_secrets(text: &str) -> String {
    text.split_inclusive('\n')
        .map(mask_line)
        .collect::<Vec<_>>()
        .concat()
}

fn mask_line(line: &str) -> String {
    let Some(start) = line.find("PASSWORD") else {
        return line.to_string();
    };
    let Some(equals) = line[start..].find('=').map(|offset| start + offset) else {
        return line.to_string();
    };
    // The text between the last two quotes after the equals sign.
    let quotes: Vec<usize> = line[equals..]
        .match_indices('\'')
        .map(|(offset, _)| equals + offset)
        .collect();
    let [.., open, close] = quotes[..] else {
        return line.to_string();
    };
    format!("{}********{}", &line[..=open], &line[close..])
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
