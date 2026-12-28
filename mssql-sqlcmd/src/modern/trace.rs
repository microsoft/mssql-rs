// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The debug and trace lines the modern commands print at verbosity 3 and 4.
//!
//! Code reports what it is doing as `tracing` events, as the rest of the
//! crate does; this layer prints those of the modern commands and the
//! container layer, and nothing the libraries underneath trace. In
//! particular not the TDS driver's (`mssql_tds`): at debug level it dumps
//! every packet it sends and receives, the login packet included, whose
//! password is only obfuscated, not protected.

use std::fmt;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::filter::{FilterExt, LevelFilter, Targets, filter_fn};
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::{self as subscriber_fmt, FmtContext, MakeWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{Layer, Registry};

use super::output::{Verbosity, mask_secrets};

/// The crate's own events: the ones of its modules and of the container layer.
const OWN_TARGET: &str = "mssql_sqlcmd";

/// Runs `work` with the events of this crate printed on standard output as
/// `verbosity` asks.
pub fn printing_events<T>(verbosity: Verbosity, work: impl FnOnce() -> T) -> T {
    printing_events_to(verbosity, std::io::stdout(), work)
}

pub(super) fn printing_events_to<T>(
    verbosity: Verbosity,
    writer: impl Write + Send + 'static,
    work: impl FnOnce() -> T,
) -> T {
    // Debug at 3, trace at 4, and nothing below.
    let level = if verbosity >= Verbosity::TRACE {
        LevelFilter::TRACE
    } else if verbosity >= Verbosity::DEBUG {
        LevelFilter::DEBUG
    } else {
        LevelFilter::OFF
    };
    let targets = Targets::new().with_target(OWN_TARGET, level);
    let printer = subscriber_fmt::layer()
        .event_format(Line)
        // The message of an event, then its other fields as `name=value`:
        // the driver reports some events as nothing but fields.
        .fmt_fields(Fields)
        .with_writer(Sink(Arc::new(Mutex::new(Box::new(writer)))))
        .with_filter(
            // Info and above are for the commands' own output.
            targets.and(filter_fn(|metadata| {
                matches!(*metadata.level(), Level::DEBUG | Level::TRACE)
            })),
        );
    // Installed for `work` only, never as the process's subscriber: this
    // library lives inside another program.
    tracing::subscriber::with_default(Registry::default().with(printer), work)
}

/// The message of an event, then its other fields as `name=value`. A string
/// field has its secrets masked before it is written as Debug text: once its
/// quotes are escaped (`\"`), a masker reading the line can no longer tell
/// where a quoted value in it ends.
struct Fields;

impl<'writer> FormatFields<'writer> for Fields {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        let mut printer = FieldPrinter {
            writer,
            result: Ok(()),
        };
        fields.record(&mut printer);
        printer.result
    }
}

struct FieldPrinter<'writer> {
    writer: Writer<'writer>,
    result: fmt::Result,
}

impl FieldPrinter<'_> {
    fn print(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if self.result.is_err() {
            return;
        }
        self.result = if field.name() == "message" {
            write!(self.writer, "{value:?}")
        } else {
            write!(self.writer, " {}={value:?}", field.name())
        };
    }
}

impl Visit for FieldPrinter<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        let masked = mask_secrets(value);
        self.print(field, &masked);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // `field = ?value` of a string, and a message that is one, is Debug
        // text with its quotes escaped: read the string back, mask it, and
        // quote it again. What is not a string and still has an escaped quote
        // in it, which hides where a quoted secret ends, is hidden whole when
        // it names a password.
        let text = format!("{value:?}");
        match unescape_debug_string(&text) {
            Some(raw) => self.print(field, &mask_secrets(&raw)),
            None if text.contains("\\\"") && names_a_password(&text) => {
                self.print(field, &Hidden);
            }
            None => self.print(field, &Plain(&text)),
        }
    }
}

/// Text that is already Debug output, written as it is.
struct Plain<'a>(&'a str);

impl fmt::Debug for Plain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

struct Hidden;

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"********\"")
    }
}

fn names_a_password(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("PASSWORD") || upper.contains("PWD")
}

/// The string that Debug output `text` is the quoted form of, or `None` when
/// it is not one.
fn unescape_debug_string(text: &str) -> Option<String> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    let mut raw = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return None,
            '\\' => match chars.next()? {
                'n' => raw.push('\n'),
                'r' => raw.push('\r'),
                't' => raw.push('\t'),
                '0' => raw.push('\0'),
                escaped @ ('\\' | '"' | '\'') => raw.push(escaped),
                'u' => {
                    if chars.next()? != '{' {
                        return None;
                    }
                    let mut digits = String::new();
                    loop {
                        match chars.next()? {
                            '}' => break,
                            digit => digits.push(digit),
                        }
                    }
                    raw.push(char::from_u32(u32::from_str_radix(&digits, 16).ok()?)?);
                }
                _ => return None,
            },
            other => raw.push(other),
        }
    }
    Some(raw)
}

/// `TRACE: message` or `DEBUG: message`, with no time, target or colour.
struct Line;

impl<S, N> FormatEvent<S, N> for Line
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        context: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let label = match *event.metadata().level() {
            Level::TRACE => "TRACE: ",
            _ => "DEBUG: ",
        };
        writer.write_str(label)?;
        // What follows the message starts with a space; an event of fields
        // only would otherwise start with one.
        let mut fields = String::new();
        context
            .field_format()
            .format_fields(Writer::new(&mut fields), event)?;
        writer.write_str(fields.trim_start())?;
        writeln!(writer)
    }
}

/// Where the lines go, with the secrets in them masked: each is written whole.
#[derive(Clone)]
struct Sink(Arc<Mutex<Box<dyn Write + Send>>>);

impl Write for Sink {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let line = mask_secrets(&String::from_utf8_lossy(buffer));
        if let Ok(mut writer) = self.0.lock() {
            // A closed standard output leaves nowhere to report to.
            let _ = writer.write_all(line.as_bytes());
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Sink {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;

    use super::*;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn printed(verbosity: Verbosity, work: impl FnOnce()) -> String {
        let shared = Shared::default();
        printing_events_to(verbosity, shared.clone(), work);
        String::from_utf8(shared.0.lock().unwrap().clone()).unwrap()
    }

    fn emit() {
        tracing::trace!("a trace");
        tracing::debug!("a debug");
        tracing::info!("an info");
    }

    #[test]
    fn trace_prints_everything_the_commands_report() {
        assert_eq!(
            printed(Verbosity::TRACE, emit),
            "TRACE: a trace\nDEBUG: a debug\n"
        );
    }

    #[test]
    fn debug_leaves_the_trace_lines_out() {
        assert_eq!(printed(Verbosity::DEBUG, emit), "DEBUG: a debug\n");
    }

    #[test]
    fn the_default_verbosity_prints_no_events() {
        assert_eq!(printed(Verbosity::INFO, emit), "");
    }

    #[test]
    fn what_other_crates_trace_is_not_printed() {
        let text = printed(Verbosity::TRACE, || {
            tracing::trace!(target: "mssql_tds::connect", "not ours");
        });
        assert_eq!(text, "");
    }

    #[test]
    fn passwords_in_a_structured_field_are_masked_whole() {
        let text = printed(Verbosity::TRACE, || {
            tracing::trace!(
                connection = r#"PWD="first SECRET_SUFFIX";UID=sa"#,
                "connecting"
            );
            tracing::trace!(connection = "PWD={a b;c};UID=sa", "connecting");
        });
        assert!(!text.contains("SECRET_SUFFIX"), "{text}");
        assert!(!text.contains("a b"), "{text}");
        assert!(!text.contains("c}"), "{text}");
        assert!(text.contains("UID=sa"), "{text}");
        assert!(text.starts_with("TRACE: connecting connection="), "{text}");
    }

    #[test]
    fn passwords_in_a_debug_field_are_masked_whole() {
        let connection = String::from(r#"PWD="first SECRET_SUFFIX";UID=sa"#);
        let braced = String::from("PWD={a b;c};UID=sa");
        let nested = Some(String::from(r#"PWD="first SECRET_SUFFIX";UID=sa"#));
        let text = printed(Verbosity::TRACE, || {
            tracing::trace!(connection = ?connection, "connecting");
            tracing::trace!(connection = ?braced, "connecting");
            tracing::trace!(connection = ?nested, "connecting");
        });
        assert!(!text.contains("SECRET_SUFFIX"), "{text}");
        assert!(!text.contains("a b"), "{text}");
        assert!(text.contains("UID=sa"), "{text}");
        // What is not a string keeps its Debug form.
        let plain = printed(Verbosity::TRACE, || {
            tracing::trace!(port = ?Some(1433), "connecting");
        });
        assert_eq!(plain, "TRACE: connecting port=Some(1433)\n");
    }

    #[test]
    fn passwords_in_a_debug_formatted_message_are_masked_whole() {
        let connection = String::from(r#"PWD="first SECRET_SUFFIX";UID=sa"#);
        let text = printed(Verbosity::TRACE, || {
            tracing::trace!("connecting: {connection:?}");
            tracing::trace!(message = ?connection);
        });
        assert!(!text.contains("SECRET_SUFFIX"), "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
        // A message with a backslash or a quote and no password is left alone.
        let plain = printed(Verbosity::TRACE, || {
            tracing::trace!(r"path C:\temp and {:?}", "quoted");
        });
        assert_eq!(plain, "TRACE: path C:\\temp and \"quoted\"\n");
    }

    #[test]
    fn debug_strings_are_read_back_as_they_were() {
        for raw in [
            "plain",
            "a\"b",
            "back\\slash",
            "tab\tnew\nline",
            "名前🚀",
            "it's",
        ] {
            assert_eq!(
                unescape_debug_string(&format!("{raw:?}")).as_deref(),
                Some(raw)
            );
        }
        assert_eq!(unescape_debug_string("Some(1)"), None);
        assert_eq!(unescape_debug_string(r#""a"b""#), None);
    }

    #[test]
    fn passwords_in_the_statements_traced_are_masked() {
        let text = printed(Verbosity::TRACE, || {
            tracing::trace!("Running query: ALTER LOGIN [sa] WITH PASSWORD = N'hunter2';");
        });
        assert_eq!(
            text,
            "TRACE: Running query: ALTER LOGIN [sa] WITH PASSWORD = N'********';\n"
        );
    }
}
