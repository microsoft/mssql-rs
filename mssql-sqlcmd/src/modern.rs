// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The modern commands: `create`, `start`, `stop` and `delete`, the commands
//! go-sqlcmd has that make and manage SQL Server containers.
//!
//! They keep their state in the sqlconfig file ([`config`]) in go-sqlcmd's
//! format, so the two tools can manage each other's containers.

use std::ffi::OsString;

use clap::Parser;

use crate::container::RuntimeCatalog;

pub mod cli;
pub mod config;
pub mod create;
pub mod environment;
pub mod error;
pub mod lifecycle;
pub mod output;
mod profile;
pub mod ready;
pub mod secret;
pub mod selection;
pub mod shell;
pub mod sql;
pub mod tags;
pub mod trace;

#[cfg(test)]
mod testing;

pub use cli::is_modern_command;

use cli::{Cli, dispatch};
use environment::{Environment, HttpProbe, StdinPrompt, SystemClock, is_local_port_free, os_user};
use output::{Output, Verbosity};
use sql::TdsConnector;

/// Runs the modern command on `arguments`, the first of which is the
/// program's name, and returns the exit code of the process.
pub fn run<I, T>(arguments: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    // Usage and errors name the program as go-sqlcmd does, not by the path it
    // was started from.
    let arguments = arguments
        .into_iter()
        .enumerate()
        .map(|(index, argument)| match index {
            0 => OsString::from("sqlcmd"),
            _ => argument.into(),
        });
    let cli = match Cli::try_parse_from(arguments) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return i32::from(error.use_stderr());
        }
    };
    let verbosity = Verbosity(cli.verbosity);
    trace::printing_events(verbosity, || {
        let mut out = Output::stdout(verbosity);
        let runtimes = RuntimeCatalog::standard();
        let user = os_user();
        let clock = SystemClock::new();
        let environment = Environment {
            runtimes: &runtimes,
            sql: &TdsConnector,
            web: &HttpProbe,
            prompt: &StdinPrompt,
            clock: &clock,
            is_port_free: &is_local_port_free,
            eula_accepted: std::env::var_os("SQLCMD_ACCEPT_EULA").is_some_and(|v| !v.is_empty()),
            os_user: &user,
        };
        match dispatch(&cli, &environment, &mut out) {
            Ok(()) => 0,
            Err(error) => {
                out.show_hints(error.hints());
                eprintln!("Error: {}", error.message());
                1
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_succeeds() {
        assert_eq!(run(["sqlcmd.exe", "create", "mssql", "--help"]), 0);
    }

    #[test]
    fn a_command_line_that_does_not_parse_exits_with_one() {
        assert_eq!(run(["sqlcmd", "start", "unexpected"]), 1);
        assert_eq!(
            run([
                "sqlcmd",
                "create",
                "mssql",
                "--password-encryption",
                "rot13"
            ]),
            1
        );
    }

    #[test]
    fn a_command_that_fails_exits_with_one() {
        let folder = tempfile::tempdir().unwrap();
        let config = folder.path().join("sqlconfig");
        let arguments = ["sqlcmd", "start", "--sqlconfig", config.to_str().unwrap()];
        // No context: the command stops before it reaches a container tool.
        assert_eq!(run(arguments), 1);
        assert!(
            config.exists(),
            "the config file is made, as go-sqlcmd makes it"
        );
    }
}
