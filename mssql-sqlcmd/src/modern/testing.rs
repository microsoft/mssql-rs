// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Fakes of everything a command reaches outside the process for.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use super::config::ConfigFile;
use super::create::CreateMssql;
use super::environment::{Clock, Environment, Prompt, RuntimeResolver, UrlProbe};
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

/// A clock that moves only when something waits on it.
#[derive(Default)]
pub(crate) struct FakeClock {
    now: Cell<Duration>,
    pauses: RefCell<Vec<Duration>>,
}

impl FakeClock {
    pub(crate) fn advance(&self, by: Duration) {
        self.now.set(self.now.get() + by);
    }

    /// Each pause that was waited, in order.
    pub(crate) fn pauses(&self) -> Vec<Duration> {
        self.pauses.borrow().clone()
    }
}

impl Clock for FakeClock {
    fn elapsed(&self) -> Duration {
        self.now.get()
    }

    fn sleep(&self, pause: Duration) {
        self.pauses.borrow_mut().push(pause);
        self.advance(pause);
    }
}

/// Watches whether the config file's lock is held at the moments something
/// outside the process is asked for, which should not wait with the file locked.
pub(crate) struct LockProbe {
    lock_file: PathBuf,
    asked: RefCell<Vec<(String, bool)>>,
}

impl LockProbe {
    fn new(config: &Path) -> Self {
        let mut name = config.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        Self {
            lock_file: config.with_file_name(name),
            asked: RefCell::default(),
        }
    }

    /// Notes `what` and whether the lock was held as it was asked.
    fn observe(&self, what: &str) {
        let held = match File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_file)
        {
            // Another handle's lock keeps this one out; letting go of this
            // one, which got in, is the file closing.
            Ok(file) => file.try_lock().is_err(),
            Err(_) => false,
        };
        self.asked.borrow_mut().push((what.to_string(), held));
    }

    /// What was asked while the lock was held, in order.
    pub(crate) fn asked_with_the_lock_held(&self) -> Vec<String> {
        self.asked
            .borrow()
            .iter()
            .filter(|(_, held)| *held)
            .map(|(what, _)| what.clone())
            .collect()
    }

    /// Everything that was asked, in order.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked
            .borrow()
            .iter()
            .map(|(what, _)| what.clone())
            .collect()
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
    /// The time each `exec` was given, in order.
    pub exec_timeouts: RefCell<Vec<Duration>>,
    /// Where the runtime says SQL Server is reached, when not on this computer's
    /// loopback address.
    pub sql_endpoint: RefCell<Option<SqlEndpoint>>,
    /// The time each wait for the log was given.
    pub log_timeouts: RefCell<Vec<Option<Duration>>>,
    /// How long the log takes to show the line, on the harness's clock.
    pub log_wait_takes: Cell<Duration>,
    /// The log never shows the line: the wait runs out.
    pub fail_log_with_timeout: RefCell<bool>,
    /// What the next xec fails with.
    pub exec_failure: RefCell<Option<ContainerError>>,
    /// How long each inspection takes, on the harness's clock.
    pub inspect_takes: Cell<Duration>,
    /// The command a user types to drive this runtime.
    pub tool: Cell<&'static str>,
    /// The address of an engine that no command line reaches, when it is one.
    pub unreachable_by_command: RefCell<Option<String>>,
    clock: Rc<FakeClock>,
    locks: Rc<LockProbe>,
}

impl FakeRuntime {
    fn new(clock: Rc<FakeClock>, locks: Rc<LockProbe>) -> Self {
        Self {
            events: RefCell::default(),
            created: RefCell::default(),
            state: RefCell::new(Some(ContainerState { running: true })),
            exec_results: RefCell::default(),
            fail: RefCell::default(),
            exec_envs: RefCell::default(),
            exec_timeouts: RefCell::default(),
            sql_endpoint: RefCell::default(),
            log_timeouts: RefCell::default(),
            log_wait_takes: Cell::default(),
            fail_log_with_timeout: RefCell::default(),
            exec_failure: RefCell::default(),
            inspect_takes: Cell::default(),
            tool: Cell::new("docker"),
            unreachable_by_command: RefCell::default(),
            clock,
            locks,
        }
    }
}

impl FakeRuntime {
    fn record(&self, operation: &'static str, event: String) -> Result<(), ContainerError> {
        self.locks.observe(&event);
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
        self.tool.get()
    }

    fn manual_command(&self, args: &[&str]) -> Result<Vec<String>, String> {
        if let Some(address) = self.unreachable_by_command.borrow().as_ref() {
            return Err(address.clone());
        }
        Ok(std::iter::once(self.tool.get())
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect())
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
        self.locks.observe("inspect");
        self.clock.advance(self.inspect_takes.get());
        Ok(*self.state.borrow())
    }

    fn wait_for_log(
        &self,
        id: &ContainerId,
        text: &str,
        timeout: Option<Duration>,
    ) -> Result<LogWait, ContainerError> {
        self.log_timeouts.borrow_mut().push(timeout);
        self.record("logs", format!("wait {id} {text}"))?;
        let takes = if *self.fail_log_with_timeout.borrow() {
            Duration::MAX
        } else {
            self.log_wait_takes.get()
        };
        match timeout {
            Some(limit) if takes >= limit => {
                self.clock.advance(limit);
                Err(ContainerError::TimedOut {
                    operation: "logs",
                    after: limit,
                })
            }
            _ => {
                if takes != Duration::MAX {
                    self.clock.advance(takes);
                }
                Ok(LogWait::Found)
            }
        }
    }

    fn exec_with_env_within(
        &self,
        id: &ContainerId,
        env: &[EnvVar],
        command: &[&str],
        within: Duration,
    ) -> Result<ExecOutput, ContainerError> {
        self.exec_timeouts.borrow_mut().push(within);
        self.exec_envs.borrow_mut().push(
            env.iter()
                .map(|var| (var.name.clone(), var.value.clone()))
                .collect(),
        );
        self.record("exec", format!("exec {id} {}", command.join(" ")))?;
        if let Some(error) = self.exec_failure.borrow_mut().take() {
            return Err(error);
        }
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
    fn names(&self) -> Vec<String> {
        vec!["docker".into(), "podman".into()]
    }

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

/// `times` connection failures, as a server that is still starting gives.
pub(crate) fn not_up_yet(times: usize) -> Vec<SqlError> {
    (0..times)
        .map(|_| SqlError::Connect {
            server: "tcp:127.0.0.1,1433".into(),
            source: mssql_tds::error::Error::ConnectionClosed("closed".into()),
        })
        .collect()
}

/// Records the logins and the batches run over them.
pub(crate) struct FakeSql {
    locks: Rc<LockProbe>,
    pub logins: RefCell<Vec<SqlLogin>>,
    /// The time each connection was given.
    pub within: RefCell<Vec<Duration>>,
    pub queries: Rc<RefCell<Vec<String>>>,
    /// The time each batch run with [`SqlSession::query_within`] was given.
    pub limits: Rc<RefCell<Vec<Duration>>>,
    pub fail_on: RefCell<Option<&'static str>>,
    /// What a batch that returns rows answers with.
    pub rows: Rc<RefCell<Vec<String>>>,
    /// Makes the next connections fail, one error each.
    pub connect_errors: RefCell<Vec<SqlError>>,
    /// The login cannot see every database.
    pub sees_some_databases: RefCell<bool>,
}

impl FakeSql {
    fn new(locks: Rc<LockProbe>) -> Self {
        Self {
            locks,
            logins: RefCell::default(),
            within: RefCell::default(),
            queries: Rc::default(),
            limits: Rc::default(),
            fail_on: RefCell::default(),
            rows: Rc::default(),
            connect_errors: RefCell::default(),
            sees_some_databases: RefCell::default(),
        }
    }
}

struct FakeSession {
    locks: Rc<LockProbe>,
    queries: Rc<RefCell<Vec<String>>>,
    limits: Rc<RefCell<Vec<Duration>>>,
    rows: Rc<RefCell<Vec<String>>>,
    fail_on: Option<&'static str>,
    sees_some_databases: bool,
}

impl SqlConnector for FakeSql {
    fn connect(&self, login: &SqlLogin, within: Duration) -> Result<Box<dyn SqlSession>, SqlError> {
        self.locks.observe("sql connect");
        self.logins.borrow_mut().push(login.clone());
        self.within.borrow_mut().push(within);
        if let Some(error) = self.connect_errors.borrow_mut().pop() {
            return Err(error);
        }
        Ok(Box::new(FakeSession {
            locks: Rc::clone(&self.locks),
            queries: Rc::clone(&self.queries),
            limits: Rc::clone(&self.limits),
            rows: Rc::clone(&self.rows),
            fail_on: *self.fail_on.borrow(),
            sees_some_databases: *self.sees_some_databases.borrow(),
        }))
    }
}

impl SqlSession for FakeSession {
    fn query(&mut self, text: &str, out: &mut Output) -> Result<(), SqlError> {
        self.locks.observe("sql query");
        self.queries.borrow_mut().push(text.to_string());
        if self.fail_on.is_some_and(|needle| text.contains(needle)) {
            return Err(SqlError::Runtime(io::Error::other("the server said no")));
        }
        out.line("(server message)");
        Ok(())
    }

    fn query_within(
        &mut self,
        text: &str,
        out: &mut Output,
        within: Duration,
    ) -> Result<(), SqlError> {
        self.limits.borrow_mut().push(within);
        self.query(text, out)
    }

    fn first_column(&mut self, text: &str) -> Result<Vec<String>, SqlError> {
        self.locks.observe("sql query");
        self.queries.borrow_mut().push(text.to_string());
        if self.fail_on.is_some_and(|needle| text.contains(needle)) {
            return Err(SqlError::Runtime(io::Error::other("the server said no")));
        }
        if text.contains("IS_SRVROLEMEMBER") {
            let answer = if self.sees_some_databases {
                "no"
            } else {
                "yes"
            };
            return Ok(vec![answer.to_string()]);
        }
        Ok(self.rows.borrow().clone())
    }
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
    pub clock: Rc<FakeClock>,
    pub locks: Rc<LockProbe>,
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
        let clock = Rc::new(FakeClock::default());
        let locks = Rc::new(LockProbe::new(config.path()));
        let runtime = Rc::new(FakeRuntime::new(Rc::clone(&clock), Rc::clone(&locks)));
        Self {
            clock,
            sql: FakeSql::new(Rc::clone(&locks)),
            locks,
            runtimes: FakeResolver::new(Rc::clone(&runtime)),
            runtime,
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
            clock: &*self.clock,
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
