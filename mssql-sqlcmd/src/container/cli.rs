// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A runtime driven through its command line (`docker run ...`).
//!
//! This is the adapter for a runtime that has a command line and no Docker
//! Engine API to call: it runs the tool's command and reads what it prints.
//! A runtime with the API is driven through [`engine`](super::engine) instead,
//! which needs no knowledge of the tool.

use std::ops::ControlFlow;
use std::time::Duration;

use super::error::ContainerError;
use super::process::{CommandOutput, CommandRunner, Invocation, StreamEnd, SystemRunner};
use super::runtime::{
    ContainerId, ContainerRuntime, ContainerState, EnvVar, ExecOutput, LogWait, Platform,
    PortBinding, RunSpec, RuntimeKind,
};

/// A container tool run through `runner`.
#[derive(Clone, Debug)]
pub struct CliRuntime<R = SystemRunner> {
    kind: RuntimeKind,
    runner: R,
}

impl CliRuntime {
    pub fn docker() -> Self {
        Self::new(RuntimeKind::Docker, SystemRunner)
    }
}

impl<R: CommandRunner> CliRuntime<R> {
    pub fn new(kind: RuntimeKind, runner: R) -> Self {
        Self { kind, runner }
    }

    fn invocation<I>(&self, args: I) -> Invocation
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        Invocation::new(self.kind.program()).args(args)
    }

    fn launch_error(&self, source: std::io::Error) -> ContainerError {
        ContainerError::Launch {
            program: self.kind.program().to_string(),
            source,
        }
    }

    fn failed(&self, operation: &'static str, code: Option<i32>, stderr: &str) -> ContainerError {
        ContainerError::Failed {
            program: self.kind.program().to_string(),
            operation,
            code,
            stderr: stderr.trim().to_string(),
        }
    }

    /// Runs the invocation and fails unless the tool succeeded.
    fn checked(
        &self,
        operation: &'static str,
        invocation: &Invocation,
    ) -> Result<CommandOutput, ContainerError> {
        tracing::trace!("running {invocation:?}");
        let output = self
            .runner
            .output(invocation)
            .map_err(|error| self.launch_error(error))?;
        if output.success() {
            Ok(output)
        } else {
            Err(self.failed(operation, output.code, &output.stderr))
        }
    }

    fn checked_args<I>(
        &self,
        operation: &'static str,
        args: I,
    ) -> Result<CommandOutput, ContainerError>
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        self.checked(operation, &self.invocation(args))
    }
}

impl<R: CommandRunner> ContainerRuntime for CliRuntime<R> {
    fn tool(&self) -> &str {
        self.kind.program()
    }

    fn pull(
        &self,
        image: &str,
        platform: Option<&Platform>,
        on_progress: &mut dyn FnMut(&str),
    ) -> Result<(), ContainerError> {
        let invocation = self.invocation(pull_args(image, platform));
        tracing::trace!("running {invocation:?}");
        let outcome = self
            .runner
            .stream(&invocation, None, &mut |line| {
                on_progress(line);
                ControlFlow::Continue(())
            })
            .map_err(|error| self.launch_error(error))?;
        match outcome.code {
            Some(0) => Ok(()),
            code => Err(self.failed("pull", code, &outcome.stderr)),
        }
    }

    fn create(&self, spec: &RunSpec) -> Result<ContainerId, ContainerError> {
        let mut invocation = self.invocation(create_args(spec));
        invocation.env = spec
            .env
            .iter()
            .map(|var| (var.name.clone(), var.value.clone()))
            .collect();
        let output = self.checked("create", &invocation)?;
        let printed = output.stdout.trim();
        ContainerId::new(printed.lines().last().unwrap_or_default()).map_err(|_| {
            ContainerError::UnexpectedOutput {
                program: self.kind.program().to_string(),
                operation: "create",
                output: printed.to_string(),
            }
        })
    }

    fn start(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.checked_args("start", ["start", id.as_str()])?;
        Ok(())
    }

    fn stop(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.checked_args("stop", ["stop", id.as_str()])?;
        Ok(())
    }

    fn remove(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.checked_args("rm", ["rm", id.as_str()])?;
        Ok(())
    }

    fn inspect(&self, id: &ContainerId) -> Result<Option<ContainerState>, ContainerError> {
        let output = self.checked_args(
            "ps",
            [
                "ps",
                "--all",
                "--no-trunc",
                "--filter",
                &format!("id={id}"),
                "--format",
                "{{.State}}",
            ],
        )?;
        Ok(output
            .stdout
            .lines()
            .map(str::trim)
            .find(|state| !state.is_empty())
            .map(|state| ContainerState {
                running: state.eq_ignore_ascii_case("running"),
            }))
    }

    fn wait_for_log(
        &self,
        id: &ContainerId,
        text: &str,
        timeout: Option<Duration>,
    ) -> Result<LogWait, ContainerError> {
        let invocation = self.invocation(["logs", "--follow", id.as_str()]);
        tracing::trace!("running {invocation:?}");
        let outcome = self
            .runner
            .stream(&invocation, timeout, &mut |line| {
                tracing::trace!("log: {line}");
                if line.contains(text) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .map_err(|error| self.launch_error(error))?;
        match (outcome.end, outcome.code) {
            (StreamEnd::Stopped, _) => Ok(LogWait::Found),
            (StreamEnd::TimedOut, _) => Err(ContainerError::TimedOut {
                operation: "logs",
                after: timeout.unwrap_or_default(),
            }),
            (StreamEnd::Exited, Some(0)) => Ok(LogWait::StreamEnded),
            (StreamEnd::Exited, code) => Err(self.failed("logs", code, &outcome.stderr)),
        }
    }

    fn exec_with_env(
        &self,
        id: &ContainerId,
        env: &[EnvVar],
        command: &[&str],
    ) -> Result<ExecOutput, ContainerError> {
        let mut args = vec!["exec".to_string()];
        args.extend(
            env.iter()
                .flat_map(|var| ["--env".to_string(), var.name.clone()]),
        );
        args.push(id.as_str().to_string());
        args.extend(command.iter().map(|part| part.to_string()));
        let mut invocation = self.invocation(args);
        invocation.env = env
            .iter()
            .map(|var| (var.name.clone(), var.value.clone()))
            .collect();
        tracing::trace!("running {invocation:?}");
        let output = self
            .runner
            .output(&invocation)
            .map_err(|error| self.launch_error(error))?;
        tracing::trace!("stdout: {}", output.stdout.trim_end());
        tracing::trace!("stderr: {}", output.stderr.trim_end());
        Ok(ExecOutput {
            exit_code: output.code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

fn pull_args(image: &str, platform: Option<&Platform>) -> Vec<String> {
    let mut args = vec!["pull".to_string()];
    if let Some(platform) = platform {
        args.extend(["--platform".into(), platform.to_string()]);
    }
    args.push(image.to_string());
    args
}

/// The arguments of `create`. The environment is not among them: it goes in
/// the child's environment as `--env NAME`, which the tool fills from there.
fn create_args(spec: &RunSpec) -> Vec<String> {
    let mut args = vec!["create".to_string()];
    if spec.tty {
        args.push("--tty".into());
    }
    for port in &spec.ports {
        args.extend(["--publish".into(), publish_value(port)]);
    }
    if let Some(name) = &spec.name {
        args.extend(["--name".into(), name.clone()]);
    }
    if let Some(hostname) = &spec.hostname {
        args.extend(["--hostname".into(), hostname.clone()]);
    }
    if let Some(platform) = &spec.platform {
        args.extend(["--platform".into(), platform.to_string()]);
    }
    // The image was pulled, or the user said it is there already: creating
    // must not go to the registry for it.
    args.extend(["--pull".into(), "never".into()]);
    for var in &spec.env {
        args.extend(["--env".into(), var.name.clone()]);
    }
    args.push(spec.image.clone());
    args.extend(spec.command.iter().cloned());
    args
}

fn publish_value(port: &PortBinding) -> String {
    let address = match port.host_address {
        std::net::IpAddr::V4(address) => address.to_string(),
        std::net::IpAddr::V6(address) => format!("[{address}]"),
    };
    format!("{address}:{}:{}/tcp", port.host_port, port.container_port)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use super::super::process::StreamOutcome;
    use super::super::runtime::EnvVar;
    use super::*;

    /// Answers each call with the next scripted result and remembers the calls.
    #[derive(Default)]
    struct FakeRunner {
        calls: RefCell<Vec<Invocation>>,
        outputs: RefCell<VecDeque<io::Result<CommandOutput>>>,
        streams: RefCell<VecDeque<(Vec<&'static str>, StreamOutcome)>>,
    }

    impl FakeRunner {
        fn answering(output: CommandOutput) -> Self {
            let runner = Self::default();
            runner.outputs.borrow_mut().push_back(Ok(output));
            runner
        }

        fn streaming(lines: Vec<&'static str>, outcome: StreamOutcome) -> Self {
            let runner = Self::default();
            runner.streams.borrow_mut().push_back((lines, outcome));
            runner
        }

        fn only_call(&self) -> Invocation {
            let calls = self.calls.borrow();
            assert_eq!(calls.len(), 1, "{calls:?}");
            calls[0].clone()
        }
    }

    impl CommandRunner for &FakeRunner {
        fn output(&self, invocation: &Invocation) -> io::Result<CommandOutput> {
            self.calls.borrow_mut().push(invocation.clone());
            self.outputs
                .borrow_mut()
                .pop_front()
                .expect("no output scripted")
        }

        fn stream(
            &self,
            invocation: &Invocation,
            _timeout: Option<Duration>,
            on_line: &mut dyn FnMut(&str) -> ControlFlow<()>,
        ) -> io::Result<StreamOutcome> {
            self.calls.borrow_mut().push(invocation.clone());
            let (lines, outcome) = self.streams.borrow_mut().pop_front().expect("no stream");
            for line in lines {
                if on_line(line).is_break() {
                    return Ok(StreamOutcome {
                        end: StreamEnd::Stopped,
                        code: None,
                        stderr: String::new(),
                    });
                }
            }
            Ok(outcome)
        }
    }

    fn succeeded(stdout: &str) -> CommandOutput {
        CommandOutput {
            code: Some(0),
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    fn failed(code: i32, stderr: &str) -> CommandOutput {
        CommandOutput {
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.to_string(),
        }
    }

    fn exited(code: i32, stderr: &str) -> StreamOutcome {
        StreamOutcome {
            end: StreamEnd::Exited,
            code: Some(code),
            stderr: stderr.to_string(),
        }
    }

    fn runtime(runner: &FakeRunner) -> CliRuntime<&FakeRunner> {
        CliRuntime::new(RuntimeKind::Docker, runner)
    }

    fn id() -> ContainerId {
        ContainerId::new("0123abcd").unwrap()
    }

    fn spec() -> RunSpec {
        RunSpec {
            image: "mcr.microsoft.com/mssql/server:latest".into(),
            name: Some("sql1".into()),
            hostname: Some("host1".into()),
            platform: Some(Platform {
                os: "linux".into(),
                architecture: "amd64".into(),
            }),
            env: vec![
                EnvVar::new("ACCEPT_EULA", "Y"),
                EnvVar::new("MSSQL_SA_PASSWORD", "hunter2"),
            ],
            ports: vec![PortBinding {
                host_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                host_port: 1434,
                container_port: 1433,
            }],
            tty: true,
            command: vec![],
        }
    }

    #[test]
    fn create_publishes_the_port_and_keeps_secrets_off_the_command_line() {
        let runner = FakeRunner::answering(succeeded("abc123\n"));
        let created = runtime(&runner).create(&spec()).unwrap();
        assert_eq!(created.as_str(), "abc123");

        let call = runner.only_call();
        assert_eq!(call.program, "docker");
        assert_eq!(
            call.args,
            [
                "create",
                "--tty",
                "--publish",
                "0.0.0.0:1434:1433/tcp",
                "--name",
                "sql1",
                "--hostname",
                "host1",
                "--platform",
                "linux/amd64",
                "--pull",
                "never",
                "--env",
                "ACCEPT_EULA",
                "--env",
                "MSSQL_SA_PASSWORD",
                "mcr.microsoft.com/mssql/server:latest",
            ]
        );
        assert!(!call.args.iter().any(|arg| arg.contains("hunter2")));
        assert!(
            call.env
                .contains(&("MSSQL_SA_PASSWORD".to_string(), "hunter2".to_string()))
        );
    }

    #[test]
    fn create_omits_optional_flags_and_appends_the_command() {
        let mut spec = spec();
        spec.name = None;
        spec.hostname = None;
        spec.tty = false;
        spec.env.clear();
        spec.command = vec!["sleep".into(), "1".into()];
        let args = create_args(&spec);
        assert_eq!(
            args,
            [
                "create",
                "--publish",
                "0.0.0.0:1434:1433/tcp",
                "--platform",
                "linux/amd64",
                "--pull",
                "never",
                "mcr.microsoft.com/mssql/server:latest",
                "sleep",
                "1",
            ]
        );
    }

    #[test]
    fn ipv6_host_addresses_are_bracketed() {
        let port = PortBinding {
            host_address: IpAddr::V6(Ipv6Addr::LOCALHOST),
            host_port: 1433,
            container_port: 1433,
        };
        assert_eq!(publish_value(&port), "[::1]:1433:1433/tcp");
    }

    #[test]
    fn create_reports_output_that_is_not_an_id() {
        let runner = FakeRunner::answering(succeeded("\n"));
        let error = runtime(&runner).create(&spec()).unwrap_err();
        assert!(matches!(error, ContainerError::UnexpectedOutput { .. }));
    }

    #[test]
    fn a_failing_command_reports_its_exit_code_and_message() {
        let runner = FakeRunner::answering(failed(125, "Cannot connect to the Docker daemon\n"));
        let error = runtime(&runner).start(&id()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "`docker start` failed (exit code 125): Cannot connect to the Docker daemon"
        );
        assert_eq!(runner.only_call().args, ["start", "0123abcd"]);
    }

    #[test]
    fn stop_and_remove_name_the_container() {
        let runner = FakeRunner::answering(succeeded(""));
        runtime(&runner).stop(&id()).unwrap();
        assert_eq!(runner.only_call().args, ["stop", "0123abcd"]);

        let runner = FakeRunner::answering(succeeded(""));
        runtime(&runner).remove(&id()).unwrap();
        assert_eq!(runner.only_call().args, ["rm", "0123abcd"]);
    }

    #[test]
    fn inspect_reads_the_state_of_a_running_container() {
        let runner = FakeRunner::answering(succeeded("running\n"));
        let state = runtime(&runner).inspect(&id()).unwrap();
        assert_eq!(state, Some(ContainerState { running: true }));
        let call = runner.only_call();
        assert!(call.args.contains(&"--all".to_string()));
        assert!(call.args.contains(&"id=0123abcd".to_string()));
    }

    #[test]
    fn inspect_tells_a_stopped_container_from_a_missing_one() {
        let runner = FakeRunner::answering(succeeded("exited\n"));
        assert_eq!(
            runtime(&runner).inspect(&id()).unwrap(),
            Some(ContainerState { running: false })
        );
        let runner = FakeRunner::answering(succeeded("\n"));
        assert_eq!(runtime(&runner).inspect(&id()).unwrap(), None);
    }

    #[test]
    fn pull_asks_for_the_platform_and_reports_progress() {
        let runner = FakeRunner::streaming(vec!["layer 1", "layer 2"], exited(0, ""));
        let mut progress = Vec::new();
        let platform = spec().platform;
        runtime(&runner)
            .pull("img:tag", platform.as_ref(), &mut |line| {
                progress.push(line.to_string());
            })
            .unwrap();
        assert_eq!(progress, ["layer 1", "layer 2"]);
        assert_eq!(
            runner.only_call().args,
            ["pull", "--platform", "linux/amd64", "img:tag"]
        );
    }

    #[test]
    fn without_a_platform_the_tool_uses_its_own() {
        let runner = FakeRunner::streaming(vec![], exited(0, ""));
        runtime(&runner).pull("img:tag", None, &mut |_| {}).unwrap();
        assert_eq!(runner.only_call().args, ["pull", "img:tag"]);

        let runner = FakeRunner::answering(succeeded("abc123\n"));
        let spec = RunSpec {
            platform: None,
            ..spec()
        };
        runtime(&runner).create(&spec).unwrap();
        assert!(!runner.only_call().args.contains(&"--platform".to_string()));
    }

    #[test]
    fn pull_failure_carries_the_tools_message() {
        let runner = FakeRunner::streaming(vec![], exited(1, "manifest unknown\n"));
        let error = runtime(&runner)
            .pull("img:tag", spec().platform.as_ref(), &mut |_| {})
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "`docker pull` failed (exit code 1): manifest unknown"
        );
    }

    #[test]
    fn wait_for_log_stops_at_the_line_with_the_text() {
        let runner = FakeRunner::streaming(
            vec!["starting", "The default language (LCID 0) ok", "later"],
            exited(0, ""),
        );
        let wait = runtime(&runner)
            .wait_for_log(&id(), "The default language", None)
            .unwrap();
        assert_eq!(wait, LogWait::Found);
        assert_eq!(runner.only_call().args, ["logs", "--follow", "0123abcd"]);
    }

    #[test]
    fn wait_for_log_reports_a_log_that_ends_without_the_text() {
        let runner = FakeRunner::streaming(vec!["starting"], exited(0, ""));
        let wait = runtime(&runner).wait_for_log(&id(), "ready", None).unwrap();
        assert_eq!(wait, LogWait::StreamEnded);
    }

    #[test]
    fn wait_for_log_fails_when_the_tool_fails() {
        let runner = FakeRunner::streaming(vec![], exited(1, "No such container: 0123abcd"));
        let error = runtime(&runner)
            .wait_for_log(&id(), "ready", None)
            .unwrap_err();
        assert!(matches!(error, ContainerError::Failed { .. }), "{error}");
    }

    #[test]
    fn wait_for_log_reports_a_timeout() {
        let outcome = StreamOutcome {
            end: StreamEnd::TimedOut,
            code: None,
            stderr: String::new(),
        };
        let runner = FakeRunner::streaming(vec![], outcome);
        let error = runtime(&runner)
            .wait_for_log(&id(), "ready", Some(Duration::from_secs(5)))
            .unwrap_err();
        assert!(matches!(error, ContainerError::TimedOut { .. }), "{error}");
    }

    #[test]
    fn exec_returns_output_even_when_the_command_fails() {
        let runner = FakeRunner::answering(CommandOutput {
            code: Some(1),
            stdout: "partial".into(),
            stderr: "boom".into(),
        });
        let output = runtime(&runner)
            .exec(&id(), &["find", "/", "-iname", "*.mdf"])
            .unwrap();
        assert_eq!(output.exit_code, Some(1));
        assert_eq!(output.stdout, "partial");
        assert_eq!(
            runner.only_call().args,
            ["exec", "0123abcd", "find", "/", "-iname", "*.mdf"]
        );
    }

    #[test]
    fn exec_passes_the_environment_to_the_tool_and_not_on_the_command_line() {
        let runner = FakeRunner::answering(succeeded(""));
        runtime(&runner)
            .exec_with_env(
                &id(),
                &[EnvVar::new("BACKUP_URL", "https://x/a.bak?sig=secret")],
                &["sh", "-c", "wget \"$BACKUP_URL\""],
            )
            .unwrap();
        let call = runner.only_call();
        assert_eq!(
            call.args,
            [
                "exec",
                "--env",
                "BACKUP_URL",
                "0123abcd",
                "sh",
                "-c",
                "wget \"$BACKUP_URL\""
            ]
        );
        assert!(!call.args.join(" ").contains("secret"));
        assert_eq!(
            call.env,
            [(
                "BACKUP_URL".to_string(),
                "https://x/a.bak?sig=secret".to_string()
            )]
        );
    }

    #[test]
    fn run_removes_a_container_that_fails_to_start() {
        let runner = FakeRunner::default();
        runner.outputs.borrow_mut().extend([
            Ok(succeeded("abc123\n")),
            Ok(failed(1, "port is already allocated")),
            Ok(succeeded("")),
        ]);
        let error = runtime(&runner).run(&spec()).unwrap_err();
        assert!(error.to_string().contains("port is already allocated"));

        let calls = runner.calls.borrow();
        let verbs: Vec<&str> = calls.iter().map(|call| call.args[0].as_str()).collect();
        assert_eq!(verbs, ["create", "start", "rm"]);
    }

    #[test]
    fn a_container_that_cannot_be_removed_either_is_named_in_the_error() {
        let runner = FakeRunner::default();
        runner.outputs.borrow_mut().extend([
            Ok(succeeded("abc123\n")),
            Ok(failed(1, "port is already allocated")),
            Ok(failed(1, "daemon is busy")),
        ]);
        let error = runtime(&runner).run(&spec()).unwrap_err();
        let text = error.to_string();
        assert!(matches!(error, ContainerError::LeftBehind { .. }), "{text}");
        for expected in [
            "abc123",
            "port is already allocated",
            "daemon is busy",
            "docker rm --force abc123",
        ] {
            assert!(text.contains(expected), "{expected} is not in {text}");
        }
    }

    #[test]
    fn a_missing_tool_is_a_launch_error() {
        let runner = FakeRunner::default();
        runner.outputs.borrow_mut().push_back(Err(io::Error::new(
            io::ErrorKind::NotFound,
            "program not found",
        )));
        let error = runtime(&runner).stop(&id()).unwrap_err();
        assert!(matches!(error, ContainerError::Launch { .. }), "{error}");
    }
}
