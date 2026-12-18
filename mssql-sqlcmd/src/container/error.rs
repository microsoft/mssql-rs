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
        "container {id} could not be started ({start}) and could not be removed ({cleanup}); remove it with `{program} rm --force {id}`"
    )]
    LeftBehind {
        program: String,
        id: String,
        start: String,
        cleanup: String,
    },

    /// A command did not finish within the time it was given.
    #[error("`{operation}` did not finish within {after:?}")]
    TimedOut {
        operation: &'static str,
        after: Duration,
    },
}

fn exit_suffix(code: Option<i32>) -> String {
    code.map(|code| format!(" (exit code {code})"))
        .unwrap_or_default()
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
