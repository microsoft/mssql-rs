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
        Ok(words) => {
            let words: Vec<String> = words
                .iter()
                .map(|word| {
                    if word.is_empty() || word.contains(char::is_whitespace) {
                        format!("\"{word}\"")
                    } else {
                        word.clone()
                    }
                })
                .collect();
            format!("remove it with `{}`", words.join(" "))
        }
        Err(address) => format!(
            "remove it from the container runtime at {address}, which no command line reaches except through its own tooling"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
