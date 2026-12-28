// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io;
use std::time::Duration;

/// Why a container runtime did not do what it was asked.
#[derive(Debug, thiserror::Error)]
pub enum ContainerError {
    /// The runtime's command could not be started, usually because it is not
    /// installed.
    #[error("unable to run `{program}`: {source}")]
    Launch {
        program: String,
        #[source]
        source: io::Error,
    },

    /// The runtime ran the command and reported a failure.
    #[error("`{program} {operation}` failed{}: {stderr}", exit_suffix(*.code))]
    Failed {
        program: String,
        operation: &'static str,
        code: Option<i32>,
        stderr: String,
    },

    /// The runtime succeeded but printed something that is not what the
    /// command is documented to print.
    #[error("`{program} {operation}` printed unexpected output: {output:?}")]
    UnexpectedOutput {
        program: String,
        operation: &'static str,
        output: String,
    },

    /// A container id was empty.
    #[error("a container id must not be empty")]
    EmptyId,

    /// A container that failed to start could not be removed either.
    #[error(
        "container {id} could not be started ({start}) and could not be removed ({cleanup}); {}",
        removal_hint(.removal)
    )]
    LeftBehind {
        id: String,
        start: String,
        cleanup: String,
        /// How to remove it by hand, as `ContainerRuntime::manual_command`
        /// says: the words of the command, or, when no command reaches the
        /// runtime's engine, the engine's address.
        removal: Result<Vec<String>, String>,
    },

    /// A command did not finish within the time it was given.
    #[error("`{operation}` did not finish within {after:?}")]
    TimedOut {
        operation: &'static str,
        after: Duration,
    },

    /// The runtime's API could not be reached: nothing listens at its address,
    /// or the runtime is not running.
    #[error("unable to reach the container runtime at {endpoint}: {source}")]
    Unreachable {
        endpoint: String,
        #[source]
        source: io::Error,
    },

    /// The runtime's API refused a request.
    #[error("the container runtime refused `{operation}` (HTTP {status}): {message}")]
    Refused {
        operation: &'static str,
        status: u16,
        message: String,
    },

    /// The runtime's API answered, but not as the API says it does.
    #[error("the container runtime at {endpoint} answered `{operation}` unexpectedly: {detail}")]
    Unexpected {
        endpoint: String,
        operation: &'static str,
        detail: String,
    },

    /// The runtime accepted a request and then reported that it failed, as a
    /// download does when the image is not there.
    #[error("the container runtime reported an error during `{operation}`: {message}")]
    Reported {
        operation: &'static str,
        message: String,
    },

    /// The output of a command is not all there, so what was read cannot be
    /// taken for all of it: it was cut short, or it is longer than is kept.
    #[error("the output of `{operation}` is incomplete: {fault}")]
    IncompleteOutput {
        operation: &'static str,
        fault: OutputFault,
    },

    /// The runtime's API and the client share no version.
    #[error(
        "the container runtime at {endpoint} speaks API version {engine}, and sqlcmd needs {needed}"
    )]
    IncompatibleApi {
        endpoint: String,
        engine: String,
        needed: String,
    },
}

/// How the output of a command is incomplete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OutputFault {
    /// The runtime's answer ended in the middle of a frame of output.
    #[error("the runtime's answer ended in the middle of a frame")]
    EndedInFrame,

    /// The runtime's answer ended in the middle of a record.
    #[error("the runtime's answer ended in the middle of a record")]
    EndedInRecord,
    /// More came than the {limit} bytes that are kept of each stream.
    #[error("it is longer than the {limit} bytes that are kept")]
    TooLong { limit: usize },
}

fn exit_suffix(code: Option<i32>) -> String {
    code.map(|code| format!(" (exit code {code})"))
        .unwrap_or_default()
}

/// What tells the user to remove a container by hand.
fn removal_hint(removal: &Result<Vec<String>, String>) -> String {
    match removal {
        Ok(words) => match command_text(words, cfg!(windows)) {
            Some(command) => format!("remove it with `{command}`"),
            None => "remove it from the container runtime it was started on, with that runtime's own tools: a command line for it needs quoting that this message cannot do safely for every shell".to_string(),
        },
        Err(address) => format!(
            "remove it from the container runtime at {address}, which no command line reaches except through its own tooling"
        ),
    }
}

/// `words` as one command line to paste into a shell, or `None` when a word
/// cannot be written so that every shell of `windows`'s kind reads it as it
/// is. A word of plain characters is left as it is; any other is single-quoted
/// for a POSIX shell, and double-quoted for cmd and PowerShell only while
/// nothing in it means anything to either.
fn command_text(words: &[String], windows: bool) -> Option<String> {
    const WINDOWS_SPECIAL: [char; 11] = ['%', '$', '`', '"', '^', '&', '|', '<', '>', '!', '\''];
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=@+,".contains(c);
    let mut quoted = Vec::with_capacity(words.len());
    for word in words {
        quoted.push(if !word.is_empty() && word.chars().all(plain) {
            word.clone()
        } else if !windows {
            format!("'{}'", word.replace('\'', r"'\''"))
        } else if word.contains(WINDOWS_SPECIAL) {
            return None;
        } else {
            format!("\"{word}\"")
        });
    }
    Some(quoted.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removal_command_is_quoted_so_that_no_shell_expands_it() {
        let words = |address: &str| {
            ["docker", "--host", address, "rm", "--force", "c0ffee"].map(String::from)
        };
        assert_eq!(
            command_text(&words("unix:///var/run/docker.sock"), false).unwrap(),
            "docker --host unix:///var/run/docker.sock rm --force c0ffee"
        );
        assert_eq!(
            command_text(&words("unix:///tmp/sql$USER.sock"), false).unwrap(),
            "docker --host 'unix:///tmp/sql$USER.sock' rm --force c0ffee"
        );
        assert_eq!(
            command_text(&words("unix:///tmp/it's here.sock"), false).unwrap(),
            r"docker --host 'unix:///tmp/it'\''s here.sock' rm --force c0ffee"
        );
        // cmd and PowerShell agree on a word in double quotes only while
        // nothing in it means anything to either.
        assert_eq!(
            command_text(&words(r"unix://C:\my sockets\a.sock"), true).unwrap(),
            r#"docker --host "unix://C:\my sockets\a.sock" rm --force c0ffee"#
        );
        assert_eq!(
            command_text(&words("unix:///tmp/sql$USER.sock"), true),
            None
        );
        assert_eq!(command_text(&words("unix:///tmp/50%.sock"), true), None);
    }

    #[test]
    fn a_left_behind_container_without_a_safe_command_gets_no_command() {
        let error = ContainerError::LeftBehind {
            id: "c0ffee".into(),
            start: "no".into(),
            cleanup: "busy".into(),
            removal: Ok(["docker", "--host", "unix:///tmp/a$b.sock", "rm"]
                .map(String::from)
                .to_vec()),
        };
        let shown = error.to_string();
        if cfg!(windows) {
            assert!(!shown.contains('`'), "{shown}");
        } else {
            assert!(shown.contains("'unix:///tmp/a$b.sock'"), "{shown}");
        }
    }

    #[test]
    fn failure_names_the_command_and_exit_code() {
        let error = ContainerError::Failed {
            program: "docker".into(),
            operation: "pull",
            code: Some(1),
            stderr: "denied".into(),
        };
        assert_eq!(
            error.to_string(),
            "`docker pull` failed (exit code 1): denied"
        );
    }

    #[test]
    fn failure_without_an_exit_code_omits_it() {
        let error = ContainerError::Failed {
            program: "docker".into(),
            operation: "stop",
            code: None,
            stderr: "killed".into(),
        };
        assert_eq!(error.to_string(), "`docker stop` failed: killed");
    }
}
