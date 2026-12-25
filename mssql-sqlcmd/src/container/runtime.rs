// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use super::error::ContainerError;

/// How long a command run in a container has to finish when its caller does
/// not say. Commands that read a whole disk or download a file should say.
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Where SQL Server in a container is reached from this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlEndpoint {
    pub address: String,
    pub port: u16,
}

/// A container's id, which only means something to the tool that made it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ContainerId(String);

impl ContainerId {
    pub fn new(id: impl Into<String>) -> Result<Self, ContainerError> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(ContainerError::EmptyId);
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ContainerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The operating system and CPU architecture an image is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)
    }
}

/// An environment variable for a container. The value can be a secret, so it
/// is left out of `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

impl EnvVar {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

impl fmt::Debug for EnvVar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvVar")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A TCP port of the container published on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortBinding {
    pub host_address: IpAddr,
    pub host_port: u16,
    pub container_port: u16,
}

/// Everything needed to create a container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSpec {
    pub image: String,
    pub name: Option<String>,
    pub hostname: Option<String>,
    /// `None` leaves the choice to the runtime, which uses its own.
    pub platform: Option<Platform>,
    pub env: Vec<EnvVar>,
    pub ports: Vec<PortBinding>,
    /// Allocates a terminal, which merges the container's stderr into the log
    /// stream [`ContainerRuntime::wait_for_log`] reads.
    pub tty: bool,
    /// Replaces the image's default command when not empty.
    pub command: Vec<String>,
}

/// What the runtime knows about a container that exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContainerState {
    pub running: bool,
}

/// What a command run inside a container printed. A command that failed is
/// still an `ExecOutput`; only a runtime that could not run it is an error.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// How [`ContainerRuntime::wait_for_log`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogWait {
    Found,
    /// The log ended without the text, as when the container exited.
    StreamEnded,
}

/// The operations sqlcmd needs from a container runtime.
///
/// What implements it is a runtime's adapter: one for every engine that speaks
/// the Docker Engine API ([`engine`](super::engine)), and one for each runtime
/// that has only a command line or an API of its own.
pub trait ContainerRuntime {
    /// The runtime's own command, as a person would type it to manage the
    /// container by hand, for the messages that tell the user how.
    fn tool(&self) -> &str;

    /// The words that run the runtime's own command with `args` against the
    /// engine this runtime is connected to, which is not always the one the
    /// command reaches on its own. The program comes first. `Err` holds the
    /// engine's address when no command line reaches that engine and no
    /// other: a command would act on whatever the tool is set to use, so none
    /// is given.
    fn manual_command(&self, args: &[&str]) -> Result<Vec<String>, String> {
        Ok(std::iter::once(self.tool())
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect())
    }

    /// Where SQL Server in the container is reached, given the port the
    /// container published for it. A runtime that publishes ports on this
    /// computer is reached on the loopback address; one that does not, as some
    /// give each container an address of its own, says where.
    fn sql_endpoint(
        &self,
        _id: &ContainerId,
        published_port: u16,
    ) -> Result<SqlEndpoint, ContainerError> {
        Ok(SqlEndpoint {
            address: "127.0.0.1".to_string(),
            port: published_port,
        })
    }

    /// Downloads `image` for `platform`, or for the runtime's own when there is
    /// none, handing the tool's progress lines to `on_progress`.
    fn pull(
        &self,
        image: &str,
        platform: Option<&Platform>,
        on_progress: &mut dyn FnMut(&str),
    ) -> Result<(), ContainerError>;

    /// Creates a container without starting it.
    fn create(&self, spec: &RunSpec) -> Result<ContainerId, ContainerError>;

    fn start(&self, id: &ContainerId) -> Result<(), ContainerError>;

    fn stop(&self, id: &ContainerId) -> Result<(), ContainerError>;

    fn remove(&self, id: &ContainerId) -> Result<(), ContainerError>;

    /// `None` when the runtime has no such container, running or not.
    fn inspect(&self, id: &ContainerId) -> Result<Option<ContainerState>, ContainerError>;

    /// Follows the container's log from its start until a line contains
    /// `text`. Without a `timeout` it waits as long as the log goes on.
    fn wait_for_log(
        &self,
        id: &ContainerId,
        text: &str,
        timeout: Option<Duration>,
    ) -> Result<LogWait, ContainerError>;

    /// Runs `command` in the running container.
    fn exec(&self, id: &ContainerId, command: &[&str]) -> Result<ExecOutput, ContainerError> {
        self.exec_with_env(id, &[], command)
    }

    /// Runs `command` in the running container with `env` set, giving it
    /// [`EXEC_TIMEOUT`]. The values go to the runtime in its own environment,
    /// not on a command line other users can read.
    fn exec_with_env(
        &self,
        id: &ContainerId,
        env: &[EnvVar],
        command: &[&str],
    ) -> Result<ExecOutput, ContainerError> {
        self.exec_with_env_within(id, env, command, EXEC_TIMEOUT)
    }

    /// Like [`exec_with_env`](Self::exec_with_env), with `within` to do all of
    /// it: start the command, read what it prints and learn how it ended. A
    /// command that is not done by then is an error, and it may still be
    /// running in the container.
    fn exec_with_env_within(
        &self,
        id: &ContainerId,
        env: &[EnvVar],
        command: &[&str],
        within: Duration,
    ) -> Result<ExecOutput, ContainerError>;

    /// Creates and starts a container. One that fails to start is removed, as
    /// nothing has recorded it yet and nobody could delete it later.
    fn run(&self, spec: &RunSpec) -> Result<ContainerId, ContainerError> {
        let id = self.create(spec)?;
        if let Err(error) = self.start(&id) {
            if let Err(cleanup) = self.remove(&id) {
                return Err(ContainerError::LeftBehind {
                    id: id.to_string(),
                    start: error.to_string(),
                    cleanup: cleanup.to_string(),
                    removal: self.manual_command(&["rm", "--force", id.as_str()]),
                });
            }
            return Err(error);
        }
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_id_must_not_be_blank() {
        assert!(matches!(
            ContainerId::new("  "),
            Err(ContainerError::EmptyId)
        ));
        assert_eq!(ContainerId::new("abc").unwrap().as_str(), "abc");
    }

    #[test]
    fn platform_displays_as_os_slash_architecture() {
        let platform = Platform {
            os: "linux".into(),
            architecture: "amd64".into(),
        };
        assert_eq!(platform.to_string(), "linux/amd64");
    }

    #[test]
    fn env_var_debug_hides_the_value() {
        let shown = format!("{:?}", EnvVar::new("MSSQL_SA_PASSWORD", "hunter2"));
        assert!(shown.contains("MSSQL_SA_PASSWORD"));
        assert!(!shown.contains("hunter2"));
    }
}
