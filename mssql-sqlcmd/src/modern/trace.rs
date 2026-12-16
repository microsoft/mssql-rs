// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The debug and trace lines the modern commands print at verbosity 3 and 4.
//!
//! Code reports what it is doing as `tracing` events, as the rest of the
//! crate does; this layer prints those of the modern commands and the
//! container layer, and nothing the libraries underneath trace.

use std::fmt;
use std::io::Write;
use std::sync::Mutex;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

use super::output::{Verbosity, mask_secrets};

const OWN_TARGET: &str = "mssql_sqlcmd::";

/// Runs `work` with the events of this crate printed on standard output as
/// `verbosity` asks.
pub fn printing_events<T>(verbosity: Verbosity, work: impl FnOnce() -> T) -> T {
    printing_events_to(verbosity, std::io::stdout(), work)
}

fn printing_events_to<T>(
    verbosity: Verbosity,
    writer: impl Write + Send + 'static,
    work: impl FnOnce() -> T,
) -> T {
    let subscriber = Registry::default().with(EventPrinter {
        verbosity,
        writer: Mutex::new(Box::new(writer)),
    });
    tracing::subscriber::with_default(subscriber, work)
}

struct EventPrinter {
    verbosity: Verbosity,
    writer: Mutex<Box<dyn Write + Send>>,
}

impl<S: Subscriber> Layer<S> for EventPrinter {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let metadata = event.metadata();
        if !metadata.target().starts_with(OWN_TARGET) {
            return;
        }
        let (label, needed) = match *metadata.level() {
            Level::TRACE => ("TRACE: ", Verbosity::TRACE),
            Level::DEBUG => ("DEBUG: ", Verbosity::DEBUG),
            _ => return,
        };
        if self.verbosity < needed {
            return;
        }
        let mut message = Message::default();
        event.record(&mut message);
        let line = mask_secrets(&format!("{label}{}\n", message.0));
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(line.as_bytes());
        }
    }
}

#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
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
