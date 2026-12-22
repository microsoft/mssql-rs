// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Fakes of everything a command reaches outside the process for.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::rc::Rc;
use std::time::Duration;

use super::config::ConfigFile;
use super::create::CreateMssql;
use super::environment::{Environment, Prompt, RuntimeResolver, UrlProbe};
use super::output::{Output, Verbosity, tests::Captured};
use super::sql::{SqlConnector, SqlError, SqlLogin, SqlSession};
use crate::container::{
    ContainerError, ContainerId, ContainerRuntime, ContainerState, Destination, EnvVar, ExecOutput,
    Found, Identity, LogWait, Origin, Platform, RunSpec, RuntimeRequest, SelectError, Selected,
    SqlEndpoint,
};

pub(crate) const CONTAINER_ID: &str = "c0ffee";

/// The options of `sqlcmd create mssql` `arguments`.
pub(crate) fn create_options(arguments: &[&str]) -> CreateMssql {
    use super::cli::{Cli, Command, CreateTarget};
    use clap::Parser;

    let command = ["sqlcmd", "create", "mssql"]
        .into_iter()
        .chain(arguments.iter().copied());
    match Cli::try_parse_from(command).unwrap().command {
        Command::Create {
            target: CreateTarget::Mssql(mssql),
        } => mssql.options,
        other => panic!("not create mssql: {other:?}"),
    }
}

/// A container runtime that records what it was asked and answers as set.
pub(crate) struct FakeRuntime {
    pub events: RefCell<Vec<String>>,
    pub created: RefCell<Vec<RunSpec>>,
    pub state: RefCell<Option<ContainerState>>,
    pub exec_results: RefCell<VecDeque<ExecOutput>>,
    pub fail: RefCell<Option<&'static str>>,
    /// The environment each `exec` was given, in order.
    pub exec_envs: RefCell<Vec<Vec<(String, String)>>>,
    /// Where the runtime says SQL Server is reached, when not on this computer's
    /// loopback address.
    pub sql_endpoint: RefCell<Option<SqlEndpoint>>,
}

impl Default for FakeRuntime {
    fn default() -> Self {
        Self {
            events: RefCell::default(),
            created: RefCell::default(),
            state: RefCell::new(Some(ContainerState { running: true })),
            exec_results: RefCell::default(),
            fail: RefCell::default(),
            exec_envs: RefCell::default(),
            sql_endpoint: RefCell::default(),
        }
    }
}

impl FakeRuntime {
    fn record(&self, operation: &'static str, event: String) -> Result<(), ContainerError> {
        self.events.borrow_mut().push(event);
        if *self.fail.borrow() == Some(operation) {
            return Err(ContainerError::Failed {
                program: "docker".into(),
                operation,
                code: Some(1),
                stderr: format!("{operation} refused"),
            });
        }
        Ok(())
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.events.borrow().clone()
    }
}

impl ContainerRuntime for FakeRuntime {
    fn tool(&self) -> &str {
        "docker"
    }

    fn sql_endpoint(
        &self,
        _id: &ContainerId,
        published_port: u16,
    ) -> Result<SqlEndpoint, ContainerError> {
        Ok(self
            .sql_endpoint
            .borrow()
            .clone()
            .unwrap_or_else(|| SqlEndpoint {
                address: "127.0.0.1".to_string(),
                port: published_port,
            }))
    }

    fn pull(
        &self,
        image: &str,
        platform: Option<&Platform>,
        _on_progress: &mut dyn FnMut(&str),
    ) -> Result<(), ContainerError> {
        let platform = platform.map_or_else(|| "native".to_string(), ToString::to_string);
        self.record("pull", format!("pull {image} {platform}"))
    }

    fn create(&self, spec: &RunSpec) -> Result<ContainerId, ContainerError> {
        self.created.borrow_mut().push(spec.clone());
        self.record("create", "create".to_string())?;
        ContainerId::new(CONTAINER_ID)
    }

    fn start(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.record("start", format!("start {id}"))
    }

    fn stop(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.record("stop", format!("stop {id}"))
    }

    fn remove(&self, id: &ContainerId) -> Result<(), ContainerError> {
        self.record("rm", format!("rm {id}"))
    }

    fn inspect(&self, _id: &ContainerId) -> Result<Option<ContainerState>, ContainerError> {
        Ok(*self.state.borrow())
    }

    fn wait_for_log(
        &self,
        id: &ContainerId,
        text: &str,
        timeout: Option<Duration>,
    ) -> Result<LogWait, ContainerError> {
        assert_eq!(timeout, None, "go-sqlcmd waits without a time limit");
        self.record("logs", format!("wait {id} {text}"))?;
        Ok(LogWait::Found)
    }

    fn exec_with_env(
        &self,
        id: &ContainerId,
        env: &[EnvVar],
        command: &[&str],
    ) -> Result<ExecOutput, ContainerError> {
        self.exec_envs.borrow_mut().push(
            env.iter()
                .map(|var| (var.name.clone(), var.value.clone()))
                .collect(),
        );
        self.record("exec", format!("exec {id} {}", command.join(" ")))?;
        Ok(self
            .exec_results
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| ExecOutput {
                exit_code: Some(0),
                // A container that holds SQL Server's own databases and nothing else.
                stdout: if command.first() == Some(&"find") {
                    "/var/opt/mssql/data/master.mdf\n".to_string()
                } else {
                    String::new()
                },
                ..ExecOutput::default()
            }))
    }
}

/// The address the fake runtime is reached at.
pub(crate) const RUNTIME_ADDRESS: &str = "npipe:////./pipe/fake_engine";

/// Hands out the fake runtime, and records what it was asked for.
pub(crate) struct FakeResolver {
    runtime: Rc<FakeRuntime>,
    pub selected: RefCell<Vec<RuntimeRequest>>,
    pub reopened: RefCell<Vec<Destination>>,
    /// The other runtimes a selection reports as found.
    pub others: RefCell<Vec<Found>>,
    /// What the next selection fails with.
    pub select_error: RefCell<Option<SelectError>>,
    /// What the next reopening fails with.
    pub reopen_error: RefCell<Option<SelectError>>,
}

impl FakeResolver {
    fn new(runtime: Rc<FakeRuntime>) -> Self {
        Self {
            runtime,
            selected: RefCell::default(),
            reopened: RefCell::default(),
            others: RefCell::default(),
            select_error: RefCell::default(),
            reopen_error: RefCell::default(),
        }
    }

    fn selected(&self, destination: Destination, origin: Origin) -> Selected {
        Selected {
            runtime: Rc::clone(&self.runtime) as Rc<dyn ContainerRuntime>,
            identity: Identity {
                name: "docker".into(),
                display: "Docker Desktop".into(),
            },
            destination,
            origin,
            others: self.others.borrow().clone(),
        }
    }
}

impl RuntimeResolver for FakeResolver {
    fn select(&self, request: &RuntimeRequest) -> Result<Selected, SelectError> {
        self.selected.borrow_mut().push(request.clone());
        if let Some(error) = self.select_error.borrow_mut().take() {
            return Err(error);
        }
        Ok(self.selected(
            Destination {
                provider: "engine".into(),
                address: RUNTIME_ADDRESS.into(),
            },
            Origin::Detected,
        ))
    }

    fn reopen(&self, destination: &Destination) -> Result<Selected, SelectError> {
        self.reopened.borrow_mut().push(destination.clone());
        if let Some(error) = self.reopen_error.borrow_mut().take() {
            return Err(error);
        }
        Ok(self.selected(destination.clone(), Origin::Configured("sqlconfig".into())))
    }
}

/// Records the logins and the batches run over them.
#[derive(Default)]
pub(crate) struct FakeSql {
    pub logins: RefCell<Vec<SqlLogin>>,
    pub queries: Rc<RefCell<Vec<String>>>,
    pub fail_on: RefCell<Option<&'static str>>,
    /// What a batch that returns rows answers with.
    pub rows: Rc<RefCell<Vec<String>>>,
    /// Makes the next connections fail, one error each.
    pub connect_errors: RefCell<Vec<SqlError>>,
}

struct FakeSession {
    queries: Rc<RefCell<Vec<String>>>,
    rows: Rc<RefCell<Vec<String>>>,
    fail_on: Option<&'static str>,
}

impl SqlConnector for FakeSql {
    fn connect(&self, login: &SqlLogin) -> Result<Box<dyn SqlSession>, SqlError> {
        self.logins.borrow_mut().push(login.clone());
        if let Some(error) = self.connect_errors.borrow_mut().pop() {
            return Err(error);
        }
        Ok(Box::new(FakeSession {
            queries: Rc::clone(&self.queries),
            rows: Rc::clone(&self.rows),
            fail_on: *self.fail_on.borrow(),
        }))
    }
}

impl SqlSession for FakeSession {
    fn query(&mut self, text: &str, out: &mut Output) -> Result<(), SqlError> {
        self.queries.borrow_mut().push(text.to_string());
        if self.fail_on.is_some_and(|needle| text.contains(needle)) {
            return Err(SqlError::Runtime(io::Error::other("the server said no")));
        }
        out.line("(server message)");
        Ok(())
    }

    fn first_column(&mut self, text: &str) -> Result<Vec<String>, SqlError> {
        self.queries.borrow_mut().push(text.to_string());
        if self.fail_on.is_some_and(|needle| text.contains(needle)) {
            return Err(SqlError::Runtime(io::Error::other("the server said no")));
        }
        Ok(self.rows.borrow().clone())
    }
}

/// What a server that has not finished starting answers a login with, once
/// for each of `times` attempts.
pub(crate) fn not_up_yet(times: u32) -> Vec<SqlError> {
    (0..times)
        .map(|_| SqlError::Connect {
            server: "tcp:127.0.0.1,1433".into(),
            source: mssql_tds::error::Error::ConnectionClosed("closed".into()),
        })
        .collect()
}

pub(crate) struct FakeWeb(pub bool);

impl UrlProbe for FakeWeb {
    fn exists(&self, _url: &str) -> bool {
        self.0
    }
}

pub(crate) struct FakePrompt(pub &'static str);

impl Prompt for FakePrompt {
    fn answer(&self) -> io::Result<String> {
        if self.0.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unexpected newline",
            ));
        }
        Ok(self.0.to_string())
    }
}

/// Fakes, a config file in a folder that goes away with the test, and the
/// output a command printed.
pub(crate) struct Harness {
    pub runtime: Rc<FakeRuntime>,
    pub runtimes: FakeResolver,
    pub sql: FakeSql,
    pub web: FakeWeb,
    pub prompt: FakePrompt,
    pub busy_ports: Vec<u16>,
    pub eula_accepted: bool,
    pub os_user: String,
    pub config: ConfigFile,
    pub out: Output,
    pub printed: Captured,
    _folder: tempfile::TempDir,
}

impl Harness {
    pub(crate) fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let config = ConfigFile::open(folder.path().join("sqlconfig")).unwrap();
        let (out, printed) = super::output::tests::output(Verbosity::INFO);
        let runtime = Rc::new(FakeRuntime::default());
        Self {
            runtimes: FakeResolver::new(Rc::clone(&runtime)),
            runtime,
            sql: FakeSql::default(),
            web: FakeWeb(true),
            prompt: FakePrompt("y"),
            busy_ports: Vec::new(),
            eula_accepted: false,
            os_user: "alice".to_string(),
            config,
            out,
            printed,
            _folder: folder,
        }
    }

    /// Runs `command` with this harness's fakes.
    pub(crate) fn run<T>(
        &mut self,
        command: impl FnOnce(&Environment<'_>, &mut ConfigFile, &mut Output) -> T,
    ) -> T {
        let busy = self.busy_ports.clone();
        let is_port_free = move |port: u16| !busy.contains(&port);
        let environment = Environment {
            runtimes: &self.runtimes,
            sql: &self.sql,
            web: &self.web,
            prompt: &self.prompt,
            is_port_free: &is_port_free,
            eula_accepted: self.eula_accepted,
            os_user: &self.os_user,
        };
        command(&environment, &mut self.config, &mut self.out)
    }

    pub(crate) fn printed(&self) -> String {
        self.printed.text()
    }

    pub(crate) fn queries(&self) -> Vec<String> {
        self.sql.queries.borrow().clone()
    }
}
