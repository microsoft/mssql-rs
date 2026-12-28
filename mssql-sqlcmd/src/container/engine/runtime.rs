// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! [`ContainerRuntime`] over the Docker Engine API.
//!
//! One adapter drives every engine that speaks the API: Docker, Podman, and
//! the ones that come after. It knows nothing of those names; the engine at
//! an address is whatever answers there.
//!
//! The trait's operations are synchronous, so each one runs its requests on a
//! runtime of its own that lives as long as the adapter.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use super::super::error::{ContainerError, OutputFault};
use super::super::provider::Identity;
use super::super::runtime::{
    ContainerId, ContainerRuntime, ContainerState, EnvVar, ExecOutput, LogWait, Platform, RunSpec,
    SqlEndpoint,
};
use super::api::{
    CreateBody, Created, Empty, ExecBody, ExecInspected, ExecStartBody, HostConfig, Inspected,
    PortBinding, PullProgress, split_reference, url_encode,
};
use super::client::{ANSWER_TIMEOUT, EngineClient};
use super::http::Request;
use super::stream::{Channel, Decoder, Encoding, LineSearch, LineSplitter};

/// Stopping waits for the container to exit, which an engine allows ten
/// seconds for before it kills it.
const STOP_TIMEOUT: Duration = Duration::from_secs(150);

/// The longest line of a log that is kept to look for a text in.
const LINE_LIMIT: usize = 64 * 1024;

/// The most of a command's output that is kept, of each of stdout and stderr.
/// More than that is an error, not a shorter output.
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

/// How long a command that has ended is waited for to report its exit code,
/// which an engine gives a moment after the command's output ends.
const EXIT_CODE_POLLS: u32 = 50;
const EXIT_CODE_WAIT: Duration = Duration::from_millis(100);

pub struct EngineRuntime {
    client: EngineClient,
    runtime: Rc<BackgroundRuntime>,
    tool: &'static str,
    output_limit: usize,
}

/// The tokio runtime that drives the requests, shut down without waiting for
/// blocking work in flight. Dropping a [`tokio::runtime::Runtime`] waits for
/// it, and a hostname lookup the operating system has not answered, as for
/// `tcp://localhost:...`, would outlive the request's time limit.
pub struct BackgroundRuntime(Option<tokio::runtime::Runtime>);

impl BackgroundRuntime {
    pub fn new(runtime: tokio::runtime::Runtime) -> Self {
        Self(Some(runtime))
    }
}

impl std::ops::Deref for BackgroundRuntime {
    type Target = tokio::runtime::Runtime;

    fn deref(&self) -> &Self::Target {
        self.0
            .as_ref()
            .expect("the runtime is only taken when it is dropped")
    }
}

impl Drop for BackgroundRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

impl EngineRuntime {
    /// `runtime` runs the requests. `identity` is what the engine said it is,
    /// which only decides what messages tell the user to type.
    pub fn new(client: EngineClient, runtime: Rc<BackgroundRuntime>, identity: &Identity) -> Self {
        let tool = match identity.name.as_str() {
            "podman" => "podman",
            // Every other engine is told about with Docker's commands, which
            // most of them take.
            _ => "docker",
        };
        Self {
            client,
            runtime,
            tool,
            output_limit: OUTPUT_LIMIT,
        }
    }

    fn container_path(&self, id: &ContainerId, rest: &str) -> String {
        self.client
            .path(&format!("/containers/{}{rest}", url_encode(id.as_str())))
    }

    /// A body that ended before it was complete is output that is not all
    /// there, with `fault` saying how; any other failure to read it is as the
    /// client reports it.
    fn body_error(
        &self,
        operation: &'static str,
        fault: OutputFault,
        error: std::io::Error,
    ) -> ContainerError {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            return ContainerError::IncompleteOutput { operation, fault };
        }
        self.client.read_error(operation, error)
    }

    async fn pull_async(
        &self,
        image: &str,
        platform: Option<&Platform>,
        on_progress: &mut dyn FnMut(&str),
    ) -> Result<(), ContainerError> {
        const OPERATION: &str = "pull";
        let (repository, tag) = split_reference(image);
        let mut target = format!("/images/create?fromImage={}", url_encode(repository));
        let tag = tag.filter(|tag| !tag.is_empty());
        // Without a tag the engine pulls every tag of the repository, and an
        // empty one (`alpine:`) says that too. A digest names its image already.
        let tag = tag.or_else(|| (!repository.contains('@')).then_some("latest"));
        if let Some(tag) = tag {
            target.push_str(&format!("&tag={}", url_encode(tag)));
        }
        if let Some(platform) = platform {
            target.push_str(&format!("&platform={}", url_encode(&platform.to_string())));
        }
        let mut response = self
            .client
            .call(
                OPERATION,
                Request::post(self.client.path(&target)),
                &[200],
                ANSWER_TIMEOUT,
            )
            .await?;

        // The download answers at once and reports as it goes, a JSON object
        // to a line; a failure partway comes as one of them.
        let mut lines = LineSplitter::new(LINE_LIMIT);
        loop {
            let piece =
                response.body.next().await.map_err(|error| {
                    self.body_error(OPERATION, OutputFault::EndedInRecord, error)
                })?;
            let (ended, complete) = match piece {
                Some(piece) => (false, lines.push(&piece)),
                None => (true, lines.finish().into_iter().collect()),
            };
            // A line that did not fit may be the one that reports the failure,
            // and what is kept of it cannot be read: that is not a success.
            if lines.truncated() {
                return Err(ContainerError::IncompleteOutput {
                    operation: OPERATION,
                    fault: OutputFault::TooLong { limit: LINE_LIMIT },
                });
            }
            for line in complete {
                report_progress(&line, ended, on_progress)?;
            }
            if ended {
                return Ok(());
            }
        }
    }

    async fn create_async(&self, spec: &RunSpec) -> Result<ContainerId, ContainerError> {
        const OPERATION: &str = "create";
        let mut exposed_ports = BTreeMap::new();
        let mut port_bindings: BTreeMap<String, Vec<PortBinding>> = BTreeMap::new();
        for port in &spec.ports {
            let key = format!("{}/tcp", port.container_port);
            exposed_ports.insert(key.clone(), Empty {});
            port_bindings.entry(key).or_default().push(PortBinding {
                host_ip: port.host_address.to_string(),
                host_port: port.host_port.to_string(),
            });
        }
        let body = CreateBody {
            image: &spec.image,
            hostname: spec.hostname.as_deref(),
            tty: spec.tty,
            env: environment(&spec.env),
            cmd: spec.command.iter().map(String::as_str).collect(),
            exposed_ports,
            host_config: HostConfig { port_bindings },
        };
        let body = serde_json::to_vec(&body)
            .map_err(|error| self.client.unexpected(OPERATION, error.to_string()))?;

        let mut query = Vec::new();
        if let Some(platform) = &spec.platform {
            query.push(format!("platform={}", url_encode(&platform.to_string())));
        }
        if let Some(name) = &spec.name {
            query.push(format!("name={}", url_encode(name)));
        }
        let mut target = String::from("/containers/create");
        if !query.is_empty() {
            target.push('?');
            target.push_str(&query.join("&"));
        }
        let mut response = self
            .client
            .call(
                OPERATION,
                Request::post_json(self.client.path(&target), body),
                &[201],
                ANSWER_TIMEOUT,
            )
            .await?;
        let created: Created = self.client.json(OPERATION, &mut response).await?;
        ContainerId::new(created.id)
    }

    /// A request that is answered with no body when it works, and is accepted
    /// too when the container is already as asked (304).
    async fn change(
        &self,
        operation: &'static str,
        request: Request,
        accepted: &[u16],
        answer_within: Duration,
    ) -> Result<(), ContainerError> {
        self.client
            .call(operation, request, accepted, answer_within)
            .await
            .map(|_| ())
    }

    async fn inspect_async(&self, id: &ContainerId) -> Result<Option<Inspected>, ContainerError> {
        const OPERATION: &str = "inspect";
        let mut response = self
            .client
            .call(
                OPERATION,
                Request::get(self.container_path(id, "/json")),
                &[200, 404],
                ANSWER_TIMEOUT,
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        self.client.json(OPERATION, &mut response).await.map(Some)
    }

    async fn wait_for_log_async(
        &self,
        id: &ContainerId,
        text: &str,
    ) -> Result<LogWait, ContainerError> {
        const OPERATION: &str = "logs";
        // The log is framed unless the container has a terminal.
        let inspected = self
            .inspect_async(id)
            .await?
            .ok_or_else(|| ContainerError::Refused {
                operation: OPERATION,
                status: 404,
                message: format!("No such container: {id}"),
            })?;
        let encoding = if inspected.config.tty {
            Encoding::Raw
        } else {
            Encoding::Multiplexed
        };
        let mut response = self
            .client
            .call(
                OPERATION,
                Request::get(self.container_path(id, "/logs?follow=true&stdout=true&stderr=false")),
                &[200],
                ANSWER_TIMEOUT,
            )
            .await?;

        let mut decoder = Decoder::new(encoding);
        let mut search = LineSearch::new(text);
        loop {
            let piece = response
                .body
                .next()
                .await
                .map_err(|error| self.client.read_error(OPERATION, error))?;
            let Some(piece) = piece else {
                decoder
                    .finish()
                    .map_err(|_| ContainerError::IncompleteOutput {
                        operation: OPERATION,
                        fault: OutputFault::EndedInFrame,
                    })?;
                return Ok(LogWait::StreamEnded);
            };
            let frames = decoder
                .feed(&piece)
                .map_err(|error| self.client.unexpected(OPERATION, error.to_string()))?;
            // The text is searched for as it arrives, so that a line too long
            // to keep does not lose it.
            if frames
                .iter()
                .filter(|frame| frame.channel == Channel::Stdout)
                .any(|frame| search.push(&frame.data))
            {
                return Ok(LogWait::Found);
            }
        }
    }

    async fn exec_async(
        &self,
        id: &ContainerId,
        env: &[EnvVar],
        command: &[&str],
    ) -> Result<ExecOutput, ContainerError> {
        const OPERATION: &str = "exec";
        // The values travel in the request's body, to the engine on this
        // computer, and not on a command line other users can read.
        let body = serde_json::to_vec(&ExecBody {
            attach_stdout: true,
            attach_stderr: true,
            tty: false,
            cmd: command.to_vec(),
            env: environment(env),
        })
        .map_err(|error| self.client.unexpected(OPERATION, error.to_string()))?;
        let mut created = self
            .client
            .call(
                OPERATION,
                Request::post_json(self.container_path(id, "/exec"), body),
                &[201],
                ANSWER_TIMEOUT,
            )
            .await?;
        let created: Created = self.client.json(OPERATION, &mut created).await?;
        let exec = url_encode(&created.id);

        let start = serde_json::to_vec(&ExecStartBody {
            detach: false,
            tty: false,
        })
        .map_err(|error| self.client.unexpected(OPERATION, error.to_string()))?;
        let mut response = self
            .client
            .call(
                OPERATION,
                Request::post_json(self.client.path(&format!("/exec/{exec}/start")), start),
                &[200],
                ANSWER_TIMEOUT,
            )
            .await?;

        let mut decoder = Decoder::new(Encoding::Multiplexed);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        while let Some(piece) = response
            .body
            .next()
            .await
            .map_err(|error| self.body_error(OPERATION, OutputFault::EndedInFrame, error))?
        {
            let frames = decoder
                .feed(&piece)
                .map_err(|error| self.client.unexpected(OPERATION, error.to_string()))?;
            for frame in frames {
                let kept = match frame.channel {
                    Channel::Stdout => &mut stdout,
                    Channel::Stderr => &mut stderr,
                };
                // Output that does not fit is an error, not a shorter output:
                // a search that reads it would take it for all there was.
                if kept.len() + frame.data.len() > self.output_limit {
                    return Err(ContainerError::IncompleteOutput {
                        operation: OPERATION,
                        fault: OutputFault::TooLong {
                            limit: self.output_limit,
                        },
                    });
                }
                kept.extend_from_slice(&frame.data);
            }
        }
        decoder
            .finish()
            .map_err(|_| ContainerError::IncompleteOutput {
                operation: OPERATION,
                fault: OutputFault::EndedInFrame,
            })?;

        let exit_code = self.exec_exit_code(&exec).await?;
        Ok(ExecOutput {
            exit_code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }

    /// The exit code of a command whose output has ended. An engine that
    /// still reports it running after a few seconds is an error: the command
    /// is not known to have finished.
    async fn exec_exit_code(&self, exec: &str) -> Result<Option<i32>, ContainerError> {
        const OPERATION: &str = "exec";
        let path = self.client.path(&format!("/exec/{exec}/json"));
        for _ in 0..EXIT_CODE_POLLS {
            let mut response = self
                .client
                .call(
                    OPERATION,
                    Request::get(path.clone()),
                    &[200],
                    ANSWER_TIMEOUT,
                )
                .await?;
            let inspected: ExecInspected = self.client.json(OPERATION, &mut response).await?;
            if !inspected.running {
                return Ok(inspected.exit_code);
            }
            tokio::time::sleep(EXIT_CODE_WAIT).await;
        }
        Err(ContainerError::TimedOut {
            operation: OPERATION,
            after: EXIT_CODE_WAIT * EXIT_CODE_POLLS,
        })
    }
}

/// `NAME=value`, which is how the API takes an environment.
fn environment(env: &[EnvVar]) -> Vec<String> {
    env.iter()
        .map(|var| format!("{}={}", var.name, var.value))
        .collect()
}

/// Shows a line of a download's progress, and fails on one that reports an
/// error. A line that is not JSON is not progress and is skipped.
/// `unterminated` is whether the line is the last, which the connection ended
/// in the middle of: one that is not a whole record may have been the one that
/// reported a failure, so it is not a success.
fn report_progress(
    line: &str,
    unterminated: bool,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(), ContainerError> {
    if line.trim().is_empty() {
        return Ok(());
    }
    let Ok(progress) = serde_json::from_str::<PullProgress>(line) else {
        if unterminated {
            return Err(ContainerError::IncompleteOutput {
                operation: "pull",
                fault: OutputFault::EndedInRecord,
            });
        }
        tracing::trace!("skipped a line of the download that is not JSON");
        return Ok(());
    };
    if !progress.error.is_empty() {
        return Err(ContainerError::Reported {
            operation: "pull",
            message: progress.error,
        });
    }
    let text = progress.text();
    if !text.is_empty() {
        on_progress(&text);
    }
    Ok(())
}

impl ContainerRuntime for EngineRuntime {
    fn tool(&self) -> &str {
        self.tool
    }

    fn manual_command(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let endpoint = self.client.endpoint();
        // Docker's flag names the engine to reach. Podman's is for a remote
        // one and takes no pipe, and a pipe does not say which connection
        // Podman's own command uses, so no command reaches that engine.
        let flag = match self.tool {
            "podman" if endpoint.starts_with("npipe:") => return Err(endpoint),
            "podman" => "--url",
            _ => "--host",
        };
        Ok([self.tool, flag]
            .into_iter()
            .map(str::to_string)
            .chain(std::iter::once(endpoint))
            .chain(args.iter().map(|arg| (*arg).to_string()))
            .collect())
    }

    fn sql_endpoint(
        &self,
        id: &ContainerId,
        published_port: u16,
    ) -> Result<SqlEndpoint, ContainerError> {
        // The port was published on the address the container was made with,
        // which is not always the IPv4 loopback one, and a saved runtime
        // cannot remember it: the engine is asked.
        let address = self
            .runtime
            .block_on(self.inspect_async(id))?
            .and_then(|inspected| inspected.published_address(published_port))
            .unwrap_or_else(|| "127.0.0.1".to_string());
        Ok(SqlEndpoint {
            address,
            port: published_port,
        })
    }

    fn pull(
        &self,
        image: &str,
        platform: Option<&Platform>,
        on_progress: &mut dyn FnMut(&str),
    ) -> Result<(), ContainerError> {
        self.runtime
            .block_on(self.pull_async(image, platform, on_progress))
    }

    fn create(&self, spec: &RunSpec) -> Result<ContainerId, ContainerError> {
        self.runtime.block_on(self.create_async(spec))
    }

    fn start(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.runtime.block_on(self.change(
            "start",
            Request::post(self.container_path(id, "/start")),
            &[204, 304],
            ANSWER_TIMEOUT,
        ))
    }

    fn stop(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.runtime.block_on(self.change(
            "stop",
            Request::post(self.container_path(id, "/stop")),
            &[204, 304],
            STOP_TIMEOUT,
        ))
    }

    fn remove(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.runtime.block_on(self.change(
            "remove",
            Request::delete(self.container_path(id, "")),
            &[204],
            ANSWER_TIMEOUT,
        ))
    }

    fn inspect(&self, id: &ContainerId) -> Result<Option<ContainerState>, ContainerError> {
        let inspected = self.runtime.block_on(self.inspect_async(id))?;
        Ok(inspected.map(|inspected| ContainerState {
            running: inspected.state.running,
        }))
    }

    fn wait_for_log(
        &self,
        id: &ContainerId,
        text: &str,
        timeout: Option<Duration>,
    ) -> Result<LogWait, ContainerError> {
        let wait = self.wait_for_log_async(id, text);
        match timeout {
            None => self.runtime.block_on(wait),
            Some(after) => self.runtime.block_on(async {
                tokio::time::timeout(after, wait)
                    .await
                    .map_err(|_| ContainerError::TimedOut {
                        operation: "logs",
                        after,
                    })?
            }),
        }
    }

    fn exec_with_env_within(
        &self,
        id: &ContainerId,
        env: &[EnvVar],
        command: &[&str],
        within: Duration,
    ) -> Result<ExecOutput, ContainerError> {
        self.runtime.block_on(async {
            tokio::time::timeout(within, self.exec_async(id, env, command))
                .await
                .map_err(|_| ContainerError::TimedOut {
                    operation: "exec",
                    after: within,
                })?
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::super::client::connect;
    use super::super::testing::{Script, ScriptedTransport};
    use super::*;
    use crate::container::runtime::PortBinding as SpecPort;

    fn version(server: &str, body: &str) -> Script {
        Script::bytes(
            format!(
                "HTTP/1.1 200 OK\r\nServer: {server}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
    }

    fn docker_version() -> Script {
        version(
            "Docker/29.10.1 (linux)",
            r#"{"Platform":{"Name":"Docker Desktop 4.102.0"},"ApiVersion":"1.57","MinAPIVersion":"1.40"}"#,
        )
    }

    fn runtime_on(clock: tokio::runtime::Builder) -> Rc<BackgroundRuntime> {
        let mut clock = clock;
        Rc::new(BackgroundRuntime::new(clock.enable_all().build().unwrap()))
    }

    /// A runtime on an engine that answers `scripts` after the version it
    /// reports on connecting, and the transport to read the requests from.
    fn engine_with(
        first: Script,
        scripts: Vec<Script>,
        clock: tokio::runtime::Builder,
    ) -> (EngineRuntime, ScriptedTransport) {
        let transport = ScriptedTransport::new(std::iter::once(first).chain(scripts));
        let runtime = runtime_on(clock);
        let (client, info) = runtime
            .block_on(connect(Box::new(transport.clone())))
            .unwrap();
        (
            EngineRuntime::new(client, runtime, &info.identity),
            transport,
        )
    }

    fn engine(scripts: Vec<Script>) -> (EngineRuntime, ScriptedTransport) {
        engine_with(
            docker_version(),
            scripts,
            tokio::runtime::Builder::new_current_thread(),
        )
    }

    fn id() -> ContainerId {
        ContainerId::new("c0ffee").unwrap()
    }

    /// The request line and the JSON body of what was sent on a connection.
    fn request(transport: &ScriptedTransport, index: usize) -> (String, serde_json::Value) {
        let sent = &transport.requests()[index];
        let line = sent.lines().next().unwrap().to_string();
        let body = sent.split_once("\r\n\r\n").map_or("", |(_, body)| body);
        (
            line,
            serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        )
    }

    fn frame(stream: u8, data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![stream, 0, 0, 0];
        bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
        bytes.extend_from_slice(data);
        bytes
    }

    fn platform() -> Platform {
        Platform {
            os: "linux".into(),
            architecture: "amd64".into(),
        }
    }

    #[test]
    fn pull_asks_for_the_tag_and_platform_and_shows_the_progress() {
        let (runtime, transport) = engine(vec![
            Script::chunked(
                200,
                &[
                    b"{\"status\":\"Pulling from mssql/server\",\"id\":\"2022-latest\"}\n",
                    b"{\"status\":\"Downloading\",\"id\":\"a1\"}\n{\"status\":\"Status: Downloaded newer image\"}\n",
                ],
            )
            .in_steps_of(7),
        ]);
        let mut shown = Vec::new();
        runtime
            .pull(
                "mcr.microsoft.com/mssql/server:2022-latest",
                Some(&platform()),
                &mut |line| shown.push(line.to_string()),
            )
            .unwrap();
        assert_eq!(
            shown,
            [
                "2022-latest: Pulling from mssql/server",
                "a1: Downloading",
                "Status: Downloaded newer image"
            ]
        );
        assert_eq!(
            request(&transport, 1).0,
            "POST /v1.45/images/create?fromImage=mcr.microsoft.com%2Fmssql%2Fserver&tag=2022-latest&platform=linux%2Famd64 HTTP/1.1"
        );
    }

    #[test]
    fn a_pull_without_a_tag_asks_for_latest_and_a_digest_asks_for_no_tag() {
        let (runtime, transport) = engine(vec![
            Script::chunked(200, &[]),
            Script::chunked(200, &[]),
            Script::chunked(200, &[]),
        ]);
        runtime
            .pull("alpine", Some(&platform()), &mut |_| {})
            .unwrap();
        runtime
            .pull("alpine@sha256:abc123", Some(&platform()), &mut |_| {})
            .unwrap();
        // An empty tag would pull every tag of the repository.
        runtime
            .pull("alpine:", Some(&platform()), &mut |_| {})
            .unwrap();
        assert_eq!(
            request(&transport, 1).0,
            "POST /v1.45/images/create?fromImage=alpine&tag=latest&platform=linux%2Famd64 HTTP/1.1"
        );
        assert_eq!(
            request(&transport, 2).0,
            "POST /v1.45/images/create?fromImage=alpine%40sha256%3Aabc123&platform=linux%2Famd64 HTTP/1.1"
        );
        assert_eq!(
            request(&transport, 3).0,
            "POST /v1.45/images/create?fromImage=alpine&tag=latest&platform=linux%2Famd64 HTTP/1.1"
        );
    }

    #[test]
    fn exec_output_cut_short_by_the_connection_is_incomplete_whichever_way_the_body_is_sent() {
        let whole = frame(1, b"/var/opt/mssql/data/master.mdf\n");
        let mut counted = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            whole.len() + 100
        )
        .into_bytes();
        counted.extend_from_slice(&whole);
        let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        chunked.extend_from_slice(format!("{:x}\r\n", whole.len()).as_bytes());
        chunked.extend_from_slice(&whole);
        chunked.extend_from_slice(b"\r\n");
        for (format, response) in [("content-length", counted), ("chunked", chunked)] {
            let (runtime, transport) = engine(vec![
                Script::json(201, r#"{"Id":"e1"}"#),
                Script::bytes(&response),
                Script::json(200, r#"{"Running":false,"ExitCode":0}"#),
            ]);
            let error = runtime.exec(&id(), &["find"]).unwrap_err();
            assert!(
                matches!(
                    error,
                    ContainerError::IncompleteOutput {
                        operation: "exec",
                        fault: OutputFault::EndedInFrame
                    }
                ),
                "{format}: {error}"
            );
            assert_eq!(transport.requests().len(), 3, "{format}");
        }
    }

    #[test]
    fn dropping_the_runtime_does_not_wait_for_blocking_work_still_running() {
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (started, running) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        // A name lookup the operating system has not answered.
        tokio.spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = held.recv_timeout(Duration::from_secs(30));
        });
        running.recv().unwrap();
        let begun = std::time::Instant::now();
        drop(BackgroundRuntime::new(tokio));
        assert!(begun.elapsed() < Duration::from_secs(10));
        let _ = release.send(());
    }

    #[test]
    fn a_pull_that_fails_partway_reports_the_engines_error() {
        let (runtime, _) = engine(vec![Script::chunked(
            200,
            &[
                b"{\"status\":\"Pulling from x\"}\n",
                b"{\"error\":\"manifest unknown\",\"errorDetail\":{\"message\":\"manifest unknown\"}}\n",
            ],
        )]);
        let error = runtime
            .pull("x:1", Some(&platform()), &mut |_| {})
            .unwrap_err();
        assert!(
            matches!(&error, ContainerError::Reported { message, .. } if message == "manifest unknown"),
            "{error}"
        );
    }

    #[test]
    fn a_pull_the_engine_refuses_says_why() {
        let (runtime, _) = engine(vec![Script::json(
            404,
            r#"{"message":"pull access denied for x"}"#,
        )]);
        let error = runtime
            .pull("x", Some(&platform()), &mut |_| {})
            .unwrap_err();
        assert!(error.to_string().contains("pull access denied"), "{error}");
    }

    #[test]
    fn a_line_of_the_download_that_is_not_json_is_skipped() {
        let (runtime, _) = engine(vec![Script::chunked(
            200,
            &[b"not json\n{\"status\":\"ok\"}\n"],
        )]);
        let mut shown = Vec::new();
        runtime
            .pull("x", Some(&platform()), &mut |line| {
                shown.push(line.to_string())
            })
            .unwrap();
        assert_eq!(shown, ["ok"]);
    }

    #[test]
    fn without_a_platform_the_engine_uses_its_own() {
        let (runtime, transport) = engine(vec![
            Script::chunked(200, &[b"{\"status\":\"ok\"}\n"]),
            Script::json(201, r#"{"Id":"c0ffee","Warnings":[]}"#),
            Script::json(201, r#"{"Id":"c0ffee","Warnings":[]}"#),
        ]);
        runtime.pull("x:1", None, &mut |_| {}).unwrap();
        let spec = RunSpec {
            image: "x:1".into(),
            name: None,
            hostname: None,
            platform: None,
            env: Vec::new(),
            ports: Vec::new(),
            tty: false,
            command: Vec::new(),
        };
        runtime.create(&spec).unwrap();
        runtime
            .create(&RunSpec {
                name: Some("n".into()),
                ..spec
            })
            .unwrap();

        assert_eq!(
            request(&transport, 1).0,
            "POST /v1.45/images/create?fromImage=x&tag=1 HTTP/1.1"
        );
        assert_eq!(
            request(&transport, 2).0,
            "POST /v1.45/containers/create HTTP/1.1"
        );
        assert_eq!(
            request(&transport, 3).0,
            "POST /v1.45/containers/create?name=n HTTP/1.1"
        );
    }

    #[test]
    fn create_sends_the_spec_in_the_form_the_api_takes() {
        let (runtime, transport) =
            engine(vec![Script::json(201, r#"{"Id":"c0ffee","Warnings":[]}"#)]);
        let created = runtime
            .create(&RunSpec {
                image: "mcr.microsoft.com/mssql/server:latest".into(),
                name: Some("my sql".into()),
                hostname: Some("db".into()),
                platform: Some(platform()),
                env: vec![
                    EnvVar::new("ACCEPT_EULA", "Y"),
                    EnvVar::new("MSSQL_SA_PASSWORD", "p@ss=word"),
                ],
                ports: vec![SpecPort {
                    host_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    host_port: 1434,
                    container_port: 1433,
                }],
                tty: true,
                command: Vec::new(),
            })
            .unwrap();
        assert_eq!(created, id());

        let (line, body) = request(&transport, 1);
        assert_eq!(
            line,
            "POST /v1.45/containers/create?platform=linux%2Famd64&name=my%20sql HTTP/1.1"
        );
        assert_eq!(body["Image"], "mcr.microsoft.com/mssql/server:latest");
        assert_eq!(body["Hostname"], "db");
        assert_eq!(body["Tty"], true);
        assert_eq!(
            body["Env"],
            serde_json::json!(["ACCEPT_EULA=Y", "MSSQL_SA_PASSWORD=p@ss=word"])
        );
        assert_eq!(body["ExposedPorts"], serde_json::json!({"1433/tcp": {}}));
        assert_eq!(
            body["HostConfig"]["PortBindings"]["1433/tcp"],
            serde_json::json!([{"HostIp": "0.0.0.0", "HostPort": "1434"}])
        );
        assert!(body.get("Cmd").is_none());
    }

    #[test]
    fn a_container_the_engine_will_not_create_says_why() {
        let (runtime, _) = engine(vec![Script::json(
            409,
            r#"{"message":"Conflict. The container name \"/x\" is already in use"}"#,
        )]);
        let spec = RunSpec {
            image: "i".into(),
            name: Some("x".into()),
            hostname: None,
            platform: Some(platform()),
            env: Vec::new(),
            ports: Vec::new(),
            tty: false,
            command: vec!["sleep".into(), "1".into()],
        };
        let error = runtime.create(&spec).unwrap_err();
        assert!(error.to_string().contains("already in use"), "{error}");
    }

    #[test]
    fn start_stop_and_remove_go_to_the_container() {
        let (runtime, transport) = engine(vec![
            Script::empty(204),
            Script::empty(304),
            Script::empty(204),
            Script::empty(204),
        ]);
        runtime.start(&id()).unwrap();
        // Already stopped is not a failure.
        runtime.stop(&id()).unwrap();
        runtime.start(&id()).unwrap();
        runtime.remove(&id()).unwrap();
        let lines: Vec<String> = (1..=4).map(|i| request(&transport, i).0).collect();
        assert_eq!(
            lines,
            [
                "POST /v1.45/containers/c0ffee/start HTTP/1.1",
                "POST /v1.45/containers/c0ffee/stop HTTP/1.1",
                "POST /v1.45/containers/c0ffee/start HTTP/1.1",
                "DELETE /v1.45/containers/c0ffee HTTP/1.1",
            ]
        );
    }

    #[test]
    fn a_container_that_is_not_there_cannot_be_started_or_removed() {
        let missing = || Script::json(404, r#"{"message":"No such container: c0ffee"}"#);
        let (runtime, _) = engine(vec![missing(), missing()]);
        assert!(
            runtime
                .start(&id())
                .unwrap_err()
                .to_string()
                .contains("No such container")
        );
        assert!(runtime.remove(&id()).is_err());
    }

    #[test]
    fn a_container_id_that_is_odd_is_escaped_in_the_path() {
        let (runtime, transport) = engine(vec![Script::empty(204)]);
        runtime.start(&ContainerId::new("a/b c").unwrap()).unwrap();
        assert_eq!(
            request(&transport, 1).0,
            "POST /v1.45/containers/a%2Fb%20c/start HTTP/1.1"
        );
    }

    #[test]
    fn inspect_reads_whether_the_container_runs_and_none_when_it_is_gone() {
        let (runtime, _) = engine(vec![
            Script::json(200, r#"{"State":{"Running":true},"Config":{"Tty":true}}"#),
            Script::json(200, r#"{"State":{"Running":false}}"#),
            Script::json(404, r#"{"message":"No such container"}"#),
        ]);
        assert_eq!(
            runtime.inspect(&id()).unwrap(),
            Some(ContainerState { running: true })
        );
        assert_eq!(
            runtime.inspect(&id()).unwrap(),
            Some(ContainerState { running: false })
        );
        assert_eq!(runtime.inspect(&id()).unwrap(), None);
    }

    fn tty_container() -> Script {
        Script::json(200, r#"{"State":{"Running":true},"Config":{"Tty":true}}"#)
    }

    #[test]
    fn the_log_is_followed_until_a_line_has_the_text_even_across_pieces() {
        let (runtime, transport) = engine(vec![
            tty_container(),
            Script::chunked(
                200,
                &[
                    b"Starting up\nSQL Server is starting\nThe default lang",
                    b"uage (LCID 1033) is English\nmore\n",
                ],
            )
            .in_steps_of(5),
        ]);
        let found = runtime
            .wait_for_log(&id(), "The default language", None)
            .unwrap();
        assert_eq!(found, LogWait::Found);
        assert_eq!(
            request(&transport, 2).0,
            "GET /v1.45/containers/c0ffee/logs?follow=true&stdout=true&stderr=false HTTP/1.1"
        );
    }

    #[test]
    fn a_log_that_ends_without_the_text_says_so() {
        let (runtime, _) = engine(vec![
            tty_container(),
            Script::stream(200, b"one\ntwo\nthree without a newline"),
        ]);
        assert_eq!(
            runtime.wait_for_log(&id(), "absent", None).unwrap(),
            LogWait::StreamEnded
        );
        // The text may be on the last line, which has no newline.
        let (runtime, _) = engine(vec![
            tty_container(),
            Script::stream(200, b"one\nthe end is here"),
        ]);
        assert_eq!(
            runtime.wait_for_log(&id(), "is here", None).unwrap(),
            LogWait::Found
        );
    }

    #[test]
    fn a_container_without_a_terminal_has_a_framed_log() {
        let mut body = frame(1, b"first\nThe default ");
        body.extend(frame(1, b"language\n"));
        let (runtime, _) = engine(vec![
            Script::json(200, r#"{"State":{"Running":true},"Config":{"Tty":false}}"#),
            Script::stream(200, &body).in_steps_of(3),
        ]);
        assert_eq!(
            runtime
                .wait_for_log(&id(), "default language", None)
                .unwrap(),
            LogWait::Found
        );
    }

    #[test]
    fn the_log_of_a_container_that_is_gone_is_an_error() {
        let (runtime, _) = engine(vec![Script::json(
            404,
            r#"{"message":"No such container"}"#,
        )]);
        assert!(runtime.wait_for_log(&id(), "x", None).is_err());
    }

    #[test]
    fn the_text_is_found_in_a_line_too_long_to_keep() {
        let mut log = b"SQL Server is now ready for client connections".to_vec();
        log.extend(std::iter::repeat_n(b'x', 2 * LINE_LIMIT));
        let (runtime, _) = engine(vec![tty_container(), Script::stream(200, &log)]);
        assert_eq!(
            runtime
                .wait_for_log(&id(), "ready for client", None)
                .unwrap(),
            LogWait::Found
        );
    }

    #[test]
    fn waiting_for_a_log_that_stays_silent_times_out() {
        let (runtime, _) = engine_with(
            docker_version(),
            vec![
                tty_container(),
                Script::bytes(b"HTTP/1.1 200 OK\r\n\r\nstarting\n").then_hang(),
            ],
            {
                let mut clock = tokio::runtime::Builder::new_current_thread();
                clock.start_paused(true);
                clock
            },
        );
        let error = runtime
            .wait_for_log(&id(), "never", Some(Duration::from_secs(30)))
            .unwrap_err();
        assert!(
            matches!(
                error,
                ContainerError::TimedOut {
                    operation: "logs",
                    ..
                }
            ),
            "{error}"
        );
    }

    fn exec_scripts(output: Vec<u8>, exit: &str) -> Vec<Script> {
        vec![
            Script::json(201, r#"{"Id":"e1"}"#),
            Script::stream(200, &output),
            Script::json(200, exit),
        ]
    }

    #[test]
    fn exec_returns_the_output_of_each_stream_and_the_exit_code() {
        let mut output = frame(1, b"/var/opt/mssql/data/master.mdf\n");
        output.extend(frame(2, b"find: denied\n"));
        let (runtime, transport) =
            engine(exec_scripts(output, r#"{"Running":false,"ExitCode":1}"#));
        let result = runtime
            .exec_with_env(
                &id(),
                &[EnvVar::new("BACKUP_URL", "https://x/?sig=secret")],
                &["find", "/", "-iname", "*.mdf"],
            )
            .unwrap();
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.stdout, "/var/opt/mssql/data/master.mdf\n");
        assert_eq!(result.stderr, "find: denied\n");

        let (line, body) = request(&transport, 1);
        assert_eq!(line, "POST /v1.45/containers/c0ffee/exec HTTP/1.1");
        assert_eq!(
            body["Cmd"],
            serde_json::json!(["find", "/", "-iname", "*.mdf"])
        );
        assert_eq!(
            body["Env"],
            serde_json::json!(["BACKUP_URL=https://x/?sig=secret"])
        );
        assert_eq!(body["Tty"], false);
        assert_eq!(
            request(&transport, 2).0,
            "POST /v1.45/exec/e1/start HTTP/1.1"
        );
        assert_eq!(request(&transport, 3).0, "GET /v1.45/exec/e1/json HTTP/1.1");
    }

    #[test]
    fn exec_output_past_the_limit_is_an_error_not_a_shorter_output() {
        let mut output = frame(1, b"0123456");
        output.extend(frame(1, b"789"));
        let (mut runtime, _) = engine(exec_scripts(output, r#"{"Running":false,"ExitCode":0}"#));
        runtime.output_limit = 10;
        // Exactly the limit is kept.
        assert_eq!(runtime.exec(&id(), &["true"]).unwrap().stdout, "0123456789");

        let mut output = frame(1, b"0123456");
        output.extend(frame(1, b"7890"));
        let (mut runtime, _) = engine(exec_scripts(output, r#"{"Running":false,"ExitCode":0}"#));
        runtime.output_limit = 10;
        let error = runtime.exec(&id(), &["true"]).unwrap_err();
        assert!(
            matches!(
                error,
                ContainerError::IncompleteOutput {
                    operation: "exec",
                    fault: OutputFault::TooLong { limit: 10 }
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn exec_output_that_ends_inside_a_frame_is_an_error() {
        let whole = frame(1, b"/var/opt/mssql/data/master.mdf\n");
        for cut in [3, 8, whole.len() - 1] {
            let (runtime, transport) = engine(exec_scripts(
                whole[..cut].to_vec(),
                r#"{"Running":false,"ExitCode":0}"#,
            ));
            let error = runtime.exec(&id(), &["find"]).unwrap_err();
            assert!(
                matches!(
                    error,
                    ContainerError::IncompleteOutput {
                        operation: "exec",
                        fault: OutputFault::EndedInFrame
                    }
                ),
                "cut at {cut}: {error}"
            );
            // The exit code of a command whose output is not known is not asked.
            assert_eq!(transport.requests().len(), 3, "cut at {cut}");
        }
    }

    #[test]
    fn exec_that_stops_answering_after_its_headers_times_out() {
        let (runtime, _) = engine_with(
            docker_version(),
            vec![
                Script::json(201, r#"{"Id":"e1"}"#),
                Script::bytes(b"HTTP/1.1 200 OK\r\n\r\n").then_hang(),
            ],
            {
                let mut clock = tokio::runtime::Builder::new_current_thread();
                clock.start_paused(true);
                clock
            },
        );
        let error = runtime
            .exec_with_env_within(&id(), &[], &["find"], Duration::from_secs(20))
            .unwrap_err();
        assert!(
            matches!(
                error,
                ContainerError::TimedOut {
                    operation: "exec",
                    after
                } if after == Duration::from_secs(20)
            ),
            "{error}"
        );
    }

    #[test]
    fn a_failure_the_engine_reports_in_the_output_is_not_a_result() {
        let mut output = frame(1, b"partial output\n");
        output.extend(frame(3, b"error from the engine"));
        let (runtime, transport) =
            engine(exec_scripts(output, r#"{"Running":false,"ExitCode":0}"#));
        let error = runtime.exec(&id(), &["find"]).unwrap_err();
        assert!(error.to_string().contains("stream 3"), "{error}");
        // The exit code of a command whose output failed is not asked.
        assert_eq!(transport.requests().len(), 3);
    }

    #[test]
    fn a_framed_log_that_ends_inside_a_frame_is_an_error() {
        let (runtime, _) = engine(vec![
            Script::json(200, r#"{"State":{"Running":true},"Config":{"Tty":false}}"#),
            Script::stream(200, &frame(1, b"starting\n")[..11]),
        ]);
        let error = runtime.wait_for_log(&id(), "ready", None).unwrap_err();
        assert!(
            matches!(
                error,
                ContainerError::IncompleteOutput {
                    operation: "logs",
                    fault: OutputFault::EndedInFrame
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn exec_waits_for_a_command_the_engine_still_reports_running() {
        let mut scripts = exec_scripts(frame(1, b"ok"), r#"{"Running":true,"ExitCode":null}"#);
        scripts.push(Script::json(200, r#"{"Running":false,"ExitCode":0}"#));
        let (runtime, transport) = engine_with(docker_version(), scripts, {
            let mut clock = tokio::runtime::Builder::new_current_thread();
            clock.start_paused(true);
            clock
        });
        let result = runtime.exec(&id(), &["true"]).unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(transport.requests().len(), 5);
    }

    #[test]
    fn a_command_the_engine_always_reports_running_is_an_error_not_a_result() {
        let mut scripts = exec_scripts(frame(1, b"ok"), r#"{"Running":true,"ExitCode":null}"#);
        scripts.extend(
            (1..EXIT_CODE_POLLS).map(|_| Script::json(200, r#"{"Running":true,"ExitCode":null}"#)),
        );
        let (runtime, _) = engine_with(docker_version(), scripts, {
            let mut clock = tokio::runtime::Builder::new_current_thread();
            clock.start_paused(true);
            clock
        });
        let error = runtime.exec(&id(), &["true"]).unwrap_err();
        assert!(
            matches!(
                error,
                ContainerError::TimedOut {
                    operation: "exec",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn a_pull_line_too_long_to_read_is_an_error_not_a_success() {
        let mut line = br#"{"error":""#.to_vec();
        line.extend(std::iter::repeat_n(b'x', 2 * LINE_LIMIT));
        line.extend_from_slice(b"\"}\n");
        let (runtime, _) = engine(vec![Script::stream(200, &line)]);
        let error = runtime
            .pull("x:1", Some(&platform()), &mut |_| {})
            .unwrap_err();
        assert!(
            matches!(
                error,
                ContainerError::IncompleteOutput {
                    operation: "pull",
                    fault: OutputFault::TooLong { .. }
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn a_pull_that_ends_inside_a_record_is_an_error_not_a_success() {
        let (runtime, _) = engine(vec![Script::stream(
            200,
            b"{\"status\":\"Pulling from x\"}\n{\"error\":\"manifest unknown",
        )]);
        let error = runtime
            .pull("x:1", Some(&platform()), &mut |_| {})
            .unwrap_err();
        assert!(
            matches!(
                error,
                ContainerError::IncompleteOutput {
                    operation: "pull",
                    fault: OutputFault::EndedInRecord
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn a_last_record_without_a_line_ending_is_read_when_it_is_whole() {
        let (runtime, _) = engine(vec![Script::stream(
            200,
            b"{\"status\":\"Pulling from x\"}\n{\"status\":\"Downloaded\"}",
        )]);
        let mut shown = Vec::new();
        runtime
            .pull("x:1", Some(&platform()), &mut |line| {
                shown.push(line.to_string())
            })
            .unwrap();
        assert_eq!(shown, ["Pulling from x", "Downloaded"]);
    }

    #[test]
    fn exec_in_a_container_that_is_not_running_says_why() {
        let (runtime, _) = engine(vec![Script::json(
            409,
            r#"{"message":"Container c0ffee is not running"}"#,
        )]);
        let error = runtime.exec(&id(), &["true"]).unwrap_err();
        assert!(error.to_string().contains("is not running"), "{error}");
    }

    #[test]
    fn the_tool_a_user_is_told_to_type_follows_what_the_engine_is() {
        let (runtime, _) = engine(Vec::new());
        assert_eq!(runtime.tool(), "docker");
        let (runtime, _) = engine_with(
            version(
                "Libpod/5.8.11 (linux)",
                r#"{"Version":"5.8.11","ApiVersion":"1.44","MinAPIVersion":"1.24"}"#,
            ),
            Vec::new(),
            tokio::runtime::Builder::new_current_thread(),
        );
        assert_eq!(runtime.tool(), "podman");
    }

    #[test]
    fn a_command_to_type_names_the_engine_it_is_for() {
        let (runtime, _) = engine(Vec::new());
        assert_eq!(
            runtime.manual_command(&["logs", "c0ffee"]),
            Ok(["docker", "--host", "scripted://engine", "logs", "c0ffee"]
                .map(String::from)
                .to_vec())
        );
        let (runtime, _) = engine_with(
            version(
                "Libpod/5.8.11 (linux)",
                r#"{"Version":"5.8.11","ApiVersion":"1.44","MinAPIVersion":"1.24"}"#,
            ),
            Vec::new(),
            tokio::runtime::Builder::new_current_thread(),
        );
        assert_eq!(
            runtime.manual_command(&["rm", "c0ffee"]),
            Ok(["podman", "--url", "scripted://engine", "rm", "c0ffee"]
                .map(String::from)
                .to_vec())
        );
    }

    #[test]
    fn no_command_is_given_for_podman_reached_by_a_pipe() {
        let transport = ScriptedTransport::new([version(
            "Libpod/5.8.11 (linux)",
            r#"{"Version":"5.8.11","ApiVersion":"1.44","MinAPIVersion":"1.24"}"#,
        )])
        .described("npipe:////./pipe/podman-machine-default");
        let runtime = runtime_on(tokio::runtime::Builder::new_current_thread());
        let (client, info) = runtime.block_on(connect(Box::new(transport))).unwrap();
        let podman = EngineRuntime::new(client, runtime, &info.identity);
        // Podman takes no pipe, and a command without one would act on
        // whichever connection the tool defaults to, not on this engine.
        assert_eq!(
            podman.manual_command(&["logs", "c0ffee"]),
            Err("npipe:////./pipe/podman-machine-default".to_string())
        );
    }

    #[test]
    fn running_a_container_that_will_not_start_removes_it() {
        let (runtime, transport) = engine(vec![
            Script::json(201, r#"{"Id":"c0ffee"}"#),
            Script::json(500, r#"{"message":"port is already allocated"}"#),
            Script::empty(204),
        ]);
        let spec = RunSpec {
            image: "i".into(),
            name: None,
            hostname: None,
            platform: Some(platform()),
            env: Vec::new(),
            ports: Vec::new(),
            tty: true,
            command: Vec::new(),
        };
        let error = runtime.run(&spec).unwrap_err();
        assert!(
            error.to_string().contains("port is already allocated"),
            "{error}"
        );
        assert_eq!(
            request(&transport, 3).0,
            "DELETE /v1.45/containers/c0ffee HTTP/1.1"
        );
    }

    #[test]
    fn a_container_left_behind_is_removed_through_the_engine_it_is_on() {
        let spec = || RunSpec {
            image: "i".into(),
            name: None,
            hostname: None,
            platform: Some(platform()),
            env: Vec::new(),
            ports: Vec::new(),
            tty: true,
            command: Vec::new(),
        };
        let failing = || {
            [
                Script::json(201, r#"{"Id":"c0ffee"}"#),
                Script::json(500, r#"{"message":"port is already allocated"}"#),
                Script::json(500, r#"{"message":"device busy"}"#),
            ]
        };

        // An engine that is not the tool's default is named in the command.
        let (runtime, _) = engine(failing().to_vec());
        let error = runtime.run(&spec()).unwrap_err().to_string();
        assert!(
            error.ends_with("remove it with `docker --host scripted://engine rm --force c0ffee`"),
            "{error}"
        );

        // Podman's pipe has no command, so the engine's address is given.
        let transport = ScriptedTransport::new(
            std::iter::once(version(
                "Libpod/5.8.11 (linux)",
                r#"{"Version":"5.8.11","ApiVersion":"1.44","MinAPIVersion":"1.24"}"#,
            ))
            .chain(failing()),
        )
        .described("npipe:////./pipe/podman-machine-default");
        let tokio = runtime_on(tokio::runtime::Builder::new_current_thread());
        let (client, info) = tokio.block_on(connect(Box::new(transport))).unwrap();
        let podman = EngineRuntime::new(client, tokio, &info.identity);
        let error = podman.run(&spec()).unwrap_err().to_string();
        assert!(
            error.contains(
                "remove it from the container runtime at npipe:////./pipe/podman-machine-default"
            ),
            "{error}"
        );
        assert!(!error.contains("podman rm"), "{error}");
    }

    #[test]
    fn the_sql_endpoint_is_where_the_engine_published_the_port() {
        let inspected = |ports: &str, bindings: &str| {
            Script::json(
                200,
                &format!(
                    r#"{{"State":{{"Running":true}},"Config":{{"Tty":true}},"NetworkSettings":{{"Ports":{ports}}},"HostConfig":{{"PortBindings":{bindings}}}}}"#
                ),
            )
        };
        let (runtime, transport) = engine(vec![
            // Published on the IPv6 loopback address only.
            inspected(r#"{"1433/tcp":[{"HostIp":"::1","HostPort":"1434"}]}"#, "{}"),
            // Every interface of both families: reached over IPv4.
            inspected(
                r#"{"1433/tcp":[{"HostIp":"::","HostPort":"1434"},{"HostIp":"0.0.0.0","HostPort":"1434"}]}"#,
                "{}",
            ),
            // Only IPv6 on every interface.
            inspected(r#"{"1433/tcp":[{"HostIp":"::","HostPort":"1434"}]}"#, "{}"),
            // What the engine reports of a port that is not published is null,
            // and the request made at creation is read instead.
            inspected(
                r#"{"1433/tcp":null}"#,
                r#"{"1433/tcp":[{"HostIp":"::1","HostPort":"1434"}]}"#,
            ),
            // A specific address, and a binding of another port beside it.
            inspected(
                r#"{"1433/tcp":[{"HostIp":"192.168.1.5","HostPort":"1434"}],"80/tcp":[{"HostIp":"::1","HostPort":"8080"}]}"#,
                "{}",
            ),
            // Nothing says where: the loopback address.
            inspected("{}", "{}"),
        ]);
        let address = |runtime: &EngineRuntime| {
            let endpoint = runtime.sql_endpoint(&id(), 1434).unwrap();
            assert_eq!(endpoint.port, 1434);
            endpoint.address
        };
        assert_eq!(address(&runtime), "::1");
        assert_eq!(address(&runtime), "127.0.0.1");
        assert_eq!(address(&runtime), "::1");
        assert_eq!(address(&runtime), "::1");
        assert_eq!(address(&runtime), "192.168.1.5");
        assert_eq!(address(&runtime), "127.0.0.1");
        assert_eq!(
            request(&transport, 1).0,
            "GET /v1.45/containers/c0ffee/json HTTP/1.1"
        );
    }

    #[test]
    fn the_sql_endpoint_of_a_container_the_engine_does_not_have_is_the_loopback_one() {
        let (runtime, _) = engine(vec![Script::json(
            404,
            r#"{"message":"No such container"}"#,
        )]);
        let endpoint = runtime.sql_endpoint(&id(), 1434).unwrap();
        assert_eq!(
            (endpoint.address.as_str(), endpoint.port),
            ("127.0.0.1", 1434)
        );
    }
}
