// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fmt;

use crate::container::{ContainerError, OutputFault};
use crate::i18n::tr;

/// A step the user can take, with the command that does it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HintExample {
    pub description: String,
    pub command: String,
}

impl HintExample {
    pub fn new(description: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            description: description.into(),
            command: command.into(),
        }
    }
}

/// Advice shown before the error that makes it needed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Hints {
    #[default]
    None,
    Suggestions(Vec<String>),
    Examples(Vec<HintExample>),
}

/// What stopped a modern command: a message for the user, and hints on what
/// to do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandError {
    message: String,
    hints: Hints,
}

impl CommandError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hints: Hints::None,
        }
    }

    /// `message`, then what went wrong underneath it.
    pub fn caused_by(message: impl fmt::Display, cause: impl fmt::Display) -> Self {
        Self::new(format!("{message}: {cause}"))
    }

    #[must_use]
    pub fn with_suggestions(mut self, suggestions: Vec<String>) -> Self {
        self.hints = Hints::Suggestions(suggestions);
        self
    }

    #[must_use]
    pub fn with_examples(mut self, examples: Vec<HintExample>) -> Self {
        self.hints = Hints::Examples(examples);
        self
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn hints(&self) -> &Hints {
        &self.hints
    }
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandError {}

/// The failures of the layers a command uses are shown as they are.
macro_rules! from_display {
    ($($source:ty),+ $(,)?) => {
        $(impl From<$source> for CommandError {
            fn from(error: $source) -> Self {
                Self::new(error.to_string())
            }
        })+
    };
}

from_display!(
    crate::container::registry::RegistryError,
    super::config::ConfigError,
    super::secret::SecretError,
    super::sql::SqlError,
    std::io::Error,
);

impl From<ContainerError> for CommandError {
    fn from(error: ContainerError) -> Self {
        Self::new(describe_container_error(&error))
    }
}

/// What a container runtime's failure says, in the user's language where the
/// failure is one the user needs to understand.
pub fn describe_container_error(error: &ContainerError) -> String {
    match error {
        ContainerError::IncompleteOutput {
            operation,
            fault: OutputFault::EndedInFrame,
        } => tr(
            "modern.container.output_ended_in_frame",
            &[("operation", operation)],
        ),
        ContainerError::IncompleteOutput {
            operation,
            fault: OutputFault::TooLong { limit },
        } => tr(
            "modern.container.output_too_long",
            &[("operation", operation), ("limit", limit)],
        ),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_that_is_not_all_there_is_told_in_the_users_language() {
        let ended = ContainerError::IncompleteOutput {
            operation: "exec",
            fault: OutputFault::EndedInFrame,
        };
        assert_eq!(
            CommandError::from(ended).message(),
            "The container runtime's output of `exec` ended in the middle of a frame, so it is not complete"
        );
        let long = ContainerError::IncompleteOutput {
            operation: "exec",
            fault: OutputFault::TooLong { limit: 100 },
        };
        assert_eq!(
            CommandError::from(long).message(),
            "The container runtime's output of `exec` is longer than 100 bytes, so it is not complete"
        );
    }

    #[test]
    fn other_failures_of_a_runtime_are_shown_as_they_are() {
        assert_eq!(
            CommandError::from(ContainerError::EmptyId).message(),
            "a container id must not be empty"
        );
    }
}
