// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The debug and trace lines the modern commands print at verbosity 3 and 4.
//!
//! Code reports what it is doing as `tracing` events, as the rest of the
//! crate does; this layer prints those of the modern commands and the
//! container layer, and nothing the libraries underneath trace.

use std::fmt;
use std::io::Write;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

use super::output::{Verbosity, mask_secrets};

const OWN_TARGET: &str = "mssql_sqlcmd::";

/// Runs `work` with the events of this crate printed as `verbosity` asks.
pub fn printing_events<T>(verbosity: Verbosity, work: impl FnOnce() -> T) -> T {
    let subscriber = Registry::default().with(EventPrinter { verbosity });
    tracing::subscriber::with_default(subscriber, work)
}

struct EventPrinter {
    verbosity: Verbosity,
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
        let _ = std::io::stdout().write_all(line.as_bytes());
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
