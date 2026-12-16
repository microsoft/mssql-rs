// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fmt;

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
    crate::container::ContainerError,
    crate::container::registry::RegistryError,
    super::config::ConfigError,
    super::secret::SecretError,
    super::sql::SqlError,
    std::io::Error,
);
