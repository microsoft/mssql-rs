// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Running T-SQL on the SQL Server in a container.

use std::io;
use std::time::Duration;

use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
use mssql_tds::connection::tds_client::{ResultSet, StatementResult, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::error::Error;
use tokio::runtime::{Builder, Runtime};

use super::output::Output;
use crate::i18n::tr;

/// How long SQL Server has, by default, to accept a connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long SQL Server has to run one batch. The batches the modern commands
/// run are short; one that takes longer is not going to answer.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long closing a connection is waited for.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// A SQL Server login with a user name and a password.
#[derive(Clone, PartialEq, Eq)]
pub struct SqlLogin {
    pub address: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub database: String,
}

impl std::fmt::Debug for SqlLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqlLogin")
            .field("address", &self.address)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SqlError {
    #[error("{}", runtime_failed(.0))]
    Runtime(#[source] io::Error),

    #[error("{}", connect_failed(.server, .source))]
    Connect {
        server: String,
        #[source]
        source: Error,
    },

    /// SQL Server did not answer a connection in time.
    #[error("{}", connect_timed_out(.server, .after))]
    ConnectTimedOut { server: String, after: Duration },

    /// SQL Server did not finish a batch in time. The connection cannot be
    /// used again: the batch may still be running.
    #[error("{}", query_timed_out(.after))]
    QueryTimedOut { after: Duration },

    /// SQL Server rejected a batch, or the connection failed while it ran.
    #[error("{0}")]
    Batch(#[from] Error),

    /// A row's first column holds a NULL or a type that has no text form here.
    #[error("{}", unsupported_value(.column_type))]
    UnsupportedValue { column_type: String },
}

fn runtime_failed(error: &io::Error) -> String {
    tr("modern.sql.runtime_failed", &[("error", error)])
}

fn connect_failed(server: &str, error: &Error) -> String {
    tr(
        "modern.sql.connect_failed",
        &[("server", &server), ("error", error)],
    )
}

fn unsupported_value(column_type: &str) -> String {
    tr("modern.sql.unsupported_value", &[("type", &column_type)])
}

fn connect_timed_out(server: &str, after: &Duration) -> String {
    tr(
        "modern.sql.connect_timed_out",
        &[("server", &server), ("seconds", &after.as_secs())],
    )
}

fn query_timed_out(after: &Duration) -> String {
    tr(
        "modern.sql.query_timed_out",
        &[("seconds", &after.as_secs())],
    )
}

/// A connection that runs batches, one after another.
pub trait SqlSession {
    /// Runs `text` as one batch and prints what the server says about it, as
    /// sqlcmd does. The batches the modern commands run return no rows. The
    /// messages are printed as each result of the batch is finished, and the
    /// rest when the batch ends or fails: the TDS client hands them over only
    /// when one of its calls returns, so a message the server sends while a
    /// statement runs, such as a restore's progress, is shown after it.
    fn query(&mut self, text: &str, out: &mut Output) -> Result<(), SqlError>;

    /// Like [`query`](Self::query), for a batch that takes longer than the
    /// others do, such as a restore: the server has `within` to finish it.
    fn query_within(
        &mut self,
        text: &str,
        out: &mut Output,
        within: Duration,
    ) -> Result<(), SqlError>;

    /// Runs `text` as one batch and returns the first column of every row it
    /// returns, as text. Strings, integers, bits and uniqueidentifiers have a
    /// text form; a NULL or any other type is an error, not a guess.
    fn first_column(&mut self, text: &str) -> Result<Vec<String>, SqlError>;
}

pub trait SqlConnector {
    /// Connects and logs in, giving the server `within` to do it.
    fn connect(&self, login: &SqlLogin, within: Duration) -> Result<Box<dyn SqlSession>, SqlError>;
}

/// Connects with `mssql-tds`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TdsConnector;

impl SqlConnector for TdsConnector {
    fn connect(&self, login: &SqlLogin, within: Duration) -> Result<Box<dyn SqlSession>, SqlError> {
        connect_tds(login, within, QUERY_TIMEOUT)
    }
}

fn connect_tds(
    login: &SqlLogin,
    within: Duration,
    query_timeout: Duration,
) -> Result<Box<dyn SqlSession>, SqlError> {
    let runtime = BackgroundRuntime::new().map_err(SqlError::Runtime)?;
    let server = format!("tcp:{},{}", login.address, login.port);
    tracing::trace!("Connecting to server {server}");
    let provider = TdsConnectionProvider::new();
    let connecting = provider.create_client(client_context(login, within), &server, None);
    let client = runtime
        .block_on(async { tokio::time::timeout(within, Box::pin(connecting)).await })
        .map_err(|_| SqlError::ConnectTimedOut {
            server: server.clone(),
            after: within,
        })?
        .map_err(|source| SqlError::Connect {
            server: server.clone(),
            source,
        })?;
    Ok(Box::new(TdsSession {
        client,
        runtime,
        query_timeout,
        broken: None,
    }))
}

/// How go-sqlcmd connects when it is not asked to encrypt: the login is
/// encrypted, and so is the rest when the server insists, with whatever
/// certificate a container's SQL Server made for itself. The provider's own
/// connect and login deadlines are set a second past `within`, which the caller
/// enforces from outside, so that the caller's deadline is always the one that
/// ends the attempt, and the error says which it was.
fn client_context(login: &SqlLogin, within: Duration) -> ClientContext {
    let mut context = ClientContext::default();
    let seconds = u32::try_from(within.as_secs() + u64::from(within.subsec_nanos() > 0) + 1)
        .unwrap_or(u32::MAX);
    context.connect_timeout = seconds;
    context.login_timeout = Some(seconds);
    context.tds_authentication_method = TdsAuthenticationMethod::Password;
    context.user_name.clone_from(&login.username);
    context.password.clone_from(&login.password);
    context.database.clone_from(&login.database);
    context.application_name = "sqlcmd".to_string();
    context.encryption_options = EncryptionOptions {
        mode: EncryptionSetting::PreferOff,
        trust_server_certificate: true,
        host_name_in_cert: None,
        server_certificate: None,
    };
    context
}

/// A runtime that is shut down without waiting for blocking work in flight.
/// Dropping a [`Runtime`] waits for it, and a name lookup the operating
/// system has not answered would keep a timed-out connection from returning.
struct BackgroundRuntime(Option<Runtime>);

impl BackgroundRuntime {
    fn new() -> io::Result<Self> {
        Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|runtime| Self(Some(runtime)))
    }

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.0
            .as_ref()
            .expect("the runtime is only taken when it is dropped")
            .block_on(future)
    }
}

impl Drop for BackgroundRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// What a [`SqlSession`] over `mssql-tds` is made of. The fields drop in this
/// order: the client before the runtime it runs on.
struct TdsSession {
    client: TdsClient,
    runtime: BackgroundRuntime,
    query_timeout: Duration,
    /// A batch timed out, so the connection is in the middle of something:
    /// how long that batch was given.
    broken: Option<Duration>,
}

impl TdsSession {
    /// What a batch that was given the query timeout came to. A session that
    /// was cut off is not used again.
    fn finish<T, E: Into<SqlError>>(
        &mut self,
        finished: Result<Result<T, E>, tokio::time::error::Elapsed>,
        within: Duration,
    ) -> Result<T, SqlError> {
        match finished {
            Ok(result) => result.map_err(Into::into),
            Err(_) => {
                self.broken = Some(within);
                Err(SqlError::QueryTimedOut { after: within })
            }
        }
    }

    fn check_usable(&self) -> Result<(), SqlError> {
        match self.broken {
            Some(after) => Err(SqlError::QueryTimedOut { after }),
            None => Ok(()),
        }
    }
}

impl SqlSession for TdsSession {
    fn query(&mut self, text: &str, out: &mut Output) -> Result<(), SqlError> {
        let within = self.query_timeout;
        self.query_within(text, out, within)
    }

    fn query_within(
        &mut self,
        text: &str,
        out: &mut Output,
        within: Duration,
    ) -> Result<(), SqlError> {
        self.check_usable()?;
        // Only what kind of statement it is: a batch can carry a password.
        let kind: Vec<&str> = text.split_whitespace().take(2).collect();
        tracing::trace!(
            "Running a {} batch of {} characters",
            kind.join(" "),
            text.len()
        );
        let finished = self.runtime.block_on(async {
            tokio::time::timeout(within, Box::pin(run_batch(&mut self.client, text, out))).await
        });
        // The messages of a batch that failed or was cut off stay with the
        // client until the next command clears them.
        for message in self.client.take_info_messages() {
            out.line(&message.message);
        }
        self.finish(finished, within)
    }

    fn first_column(&mut self, text: &str) -> Result<Vec<String>, SqlError> {
        self.check_usable()?;
        let within = self.query_timeout;
        let finished = self.runtime.block_on(async {
            tokio::time::timeout(within, Box::pin(read_first_column(&mut self.client, text))).await
        });
        self.finish(finished, within)
    }
}

impl Drop for TdsSession {
    fn drop(&mut self) {
        if self.broken.is_some() {
            return;
        }
        let _ = self.runtime.block_on(async {
            tokio::time::timeout(CLOSE_TIMEOUT, self.client.close_connection()).await
        });
    }
}

/// Runs the batch to its end and collects the first column of its rows.
async fn read_first_column(client: &mut TdsClient, text: &str) -> Result<Vec<String>, SqlError> {
    let mut values = Vec::new();
    // The batch is read to its end even after a value that cannot be used,
    // so the connection can take the next one.
    let mut unsupported = None;
    let mut result = client.execute(text.to_string(), ()).await?;
    loop {
        if matches!(result, StatementResult::Rows) {
            while let Some(row) = client.next_row().await? {
                if let Some(value) = row.first() {
                    match column_text(value) {
                        Ok(text) => values.push(text),
                        Err(error) => {
                            unsupported.get_or_insert(error);
                        }
                    }
                }
            }
        }
        if matches!(result, StatementResult::End) {
            return match unsupported {
                Some(error) => Err(error),
                None => Ok(values),
            };
        }
        result = client.advance().await?;
    }
}

fn column_text(value: &ColumnValues) -> Result<String, SqlError> {
    Ok(match value {
        ColumnValues::String(text) => text.to_utf8_string(),
        ColumnValues::TinyInt(number) => number.to_string(),
        ColumnValues::SmallInt(number) => number.to_string(),
        ColumnValues::Int(number) => number.to_string(),
        ColumnValues::BigInt(number) => number.to_string(),
        ColumnValues::Bit(bit) => u8::from(*bit).to_string(),
        ColumnValues::Uuid(id) => id.to_string().to_uppercase(),
        other => {
            return Err(SqlError::UnsupportedValue {
                column_type: type_name(other).to_string(),
            });
        }
    })
}

/// The name of the type of `value`, without the value, which can be large.
fn type_name(value: &ColumnValues) -> &'static str {
    match value {
        ColumnValues::TinyInt(_) => "TinyInt",
        ColumnValues::SmallInt(_) => "SmallInt",
        ColumnValues::Int(_) => "Int",
        ColumnValues::BigInt(_) => "BigInt",
        ColumnValues::Real(_) => "Real",
        ColumnValues::Float(_) => "Float",
        ColumnValues::Decimal(_) => "Decimal",
        ColumnValues::Numeric(_) => "Numeric",
        ColumnValues::Bit(_) => "Bit",
        ColumnValues::String(_) => "String",
        ColumnValues::DateTime(_) => "DateTime",
        ColumnValues::Date(_) => "Date",
        ColumnValues::Time(_) => "Time",
        ColumnValues::DateTime2(_) => "DateTime2",
        ColumnValues::DateTimeOffset(_) => "DateTimeOffset",
        ColumnValues::SmallDateTime(_) => "SmallDateTime",
        ColumnValues::SmallMoney(_) => "SmallMoney",
        ColumnValues::Money(_) => "Money",
        ColumnValues::Bytes(_) => "Bytes",
        ColumnValues::Xml(_) => "Xml",
        ColumnValues::Null => "Null",
        ColumnValues::Uuid(_) => "Uuid",
        ColumnValues::Json(_) => "Json",
        ColumnValues::Vector(_) => "Vector",
    }
}

/// Runs the batch to its end, printing the messages the server sends after
/// each result and discarding any rows. A message that arrives while a call is
/// pending waits for it: see [`SqlSession::query`].
async fn run_batch(client: &mut TdsClient, text: &str, out: &mut Output) -> Result<(), Error> {
    let mut result = client.execute(text.to_string(), ()).await?;
    loop {
        if matches!(result, StatementResult::Rows) {
            while client.next_row().await?.is_some() {}
        }
        for message in client.take_info_messages() {
            out.line(&message.message);
        }
        if matches!(result, StatementResult::End) {
            return Ok(());
        }
        result = client.advance().await?;
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use mssql_mock_tds::{
        ColumnDefinition, ColumnValue, InfoMessage, MockTdsServer, QueryResponse, Row, SqlDataType,
        TerminalError,
    };

    use super::super::output::{Verbosity, tests::output};
    use super::*;

    /// A mock TDS server on a thread of its own, and how to stop it.
    struct MockServer {
        port: u16,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start() -> Self {
            let (address, received) = std::sync::mpsc::channel();
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let thread = thread::spawn(move || {
                let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
                    let registry = server.query_registry();
                    let mut registry = registry.lock().await;
                    for message in ["restored", "second"] {
                        registry.register(
                            format!("PRINT '{message}'"),
                            QueryResponse::new(
                                vec![ColumnDefinition::new("id", SqlDataType::Int)],
                                vec![Row::new(vec![ColumnValue::Int(1)])],
                            )
                            .with_info_tokens(vec![InfoMessage::new(0, 0, message)]),
                        );
                    }
                    registry.register(
                        "SELECT name FROM databases".to_string(),
                        QueryResponse::new(
                            vec![ColumnDefinition::new("name", SqlDataType::NVarChar)],
                            vec![
                                Row::new(vec![ColumnValue::NVarChar("Sales".into())]),
                                Row::new(vec![ColumnValue::NVarChar("Ünïcode".into())]),
                            ],
                        ),
                    );
                    registry.register(
                        "SELECT numbers".to_string(),
                        QueryResponse::new(
                            vec![ColumnDefinition::new("n", SqlDataType::Int)],
                            vec![
                                Row::new(vec![ColumnValue::Int(1)]),
                                Row::new(vec![ColumnValue::Int(-20)]),
                            ],
                        ),
                    );
                    registry.register(
                        "SELECT nulls".to_string(),
                        QueryResponse::new(
                            vec![ColumnDefinition::new("n", SqlDataType::Int)],
                            vec![Row::new(vec![ColumnValue::Null])],
                        ),
                    );
                    registry.register(
                        "SELECT bytes".to_string(),
                        QueryResponse::new(
                            vec![ColumnDefinition::new("b", SqlDataType::VarBinaryMax)],
                            vec![Row::new(vec![ColumnValue::VarBinaryMax(vec![vec![1, 2]])])],
                        ),
                    );
                    registry.register(
                        "PRINT 'noted' THEN FAIL".to_string(),
                        QueryResponse::error_only(TerminalError::new(50000, 16, "failed"))
                            .with_info_tokens(vec![InfoMessage::new(0, 0, "noted")]),
                    );
                    registry.register(
                        "SELECT slow".to_string(),
                        QueryResponse::new(
                            vec![ColumnDefinition::new("id", SqlDataType::Int)],
                            vec![Row::new(vec![ColumnValue::Int(1)])],
                        )
                        .with_delay(Duration::from_secs(2)),
                    );
                    drop(registry);
                    address.send(server.local_addr().port()).unwrap();
                    let _ = server.run_with_shutdown(stopped).await;
                });
            });
            Self {
                port: received.recv().unwrap(),
                stop: Some(stop),
                thread: Some(thread),
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn login(port: u16) -> SqlLogin {
        SqlLogin {
            address: "127.0.0.1".to_string(),
            port,
            username: "sa".to_string(),
            password: "not-a-real-password".to_string(),
            database: "master".to_string(),
        }
    }

    #[test]
    fn a_batch_runs_over_a_sql_login() {
        let server = MockServer::start();
        let mut session = TdsConnector
            .connect(&login(server.port), CONNECT_TIMEOUT)
            .unwrap();
        let (mut out, printed) = output(Verbosity::INFO);
        session.query("PRINT 'second'", &mut out).unwrap();
        session.query("PRINT 'restored'", &mut out).unwrap();
        // Each batch ran, in order, and the same session took the next.
        assert_eq!(printed.text(), "second\nrestored\n");
    }

    #[test]
    fn the_first_column_of_every_row_comes_back_as_text() {
        let server = MockServer::start();
        let mut session = TdsConnector
            .connect(&login(server.port), CONNECT_TIMEOUT)
            .unwrap();
        assert_eq!(
            session.first_column("SELECT name FROM databases").unwrap(),
            ["Sales", "Ünïcode"]
        );
    }

    #[test]
    fn messages_the_server_sends_are_printed_when_the_batch_ends() {
        let server = MockServer::start();
        let mut session = TdsConnector
            .connect(&login(server.port), CONNECT_TIMEOUT)
            .unwrap();
        let (mut out, printed) = output(Verbosity::INFO);
        session.query("PRINT 'restored'", &mut out).unwrap();
        assert_eq!(printed.text(), "restored\n");
    }

    #[test]
    fn a_server_that_is_not_there_is_a_connect_error_naming_it() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let Err(error) = TdsConnector.connect(&login(port), CONNECT_TIMEOUT) else {
            panic!("connected to nothing");
        };
        assert!(matches!(error, SqlError::Connect { .. }), "{error}");
        assert!(
            error
                .to_string()
                .starts_with(&format!("unable to connect to tcp:127.0.0.1,{port}: ")),
            "{error}"
        );
    }

    #[test]
    fn a_server_that_never_answers_the_login_is_a_timeout_naming_it() {
        // The connection is accepted by the system and never answered.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let Err(error) = connect_tds(&login(port), Duration::from_millis(200), QUERY_TIMEOUT)
        else {
            panic!("logged in to a silent server");
        };
        assert!(
            matches!(&error, SqlError::ConnectTimedOut { after, .. } if *after == Duration::from_millis(200)),
            "{error}"
        );
        assert!(
            error.to_string().contains(&format!("127.0.0.1,{port}")),
            "{error}"
        );
        drop(listener);
    }

    #[test]
    fn a_batch_that_does_not_finish_in_time_is_a_timeout_and_ends_the_session() {
        let server = MockServer::start();
        let mut session = connect_tds(
            &login(server.port),
            CONNECT_TIMEOUT,
            Duration::from_millis(200),
        )
        .unwrap();
        let error = session.first_column("SELECT slow").unwrap_err();
        assert!(matches!(error, SqlError::QueryTimedOut { .. }), "{error}");
        // The batch may still be running on that connection: it is not reused.
        let (mut out, _) = output(Verbosity::INFO);
        let error = session.query("PRINT 'second'", &mut out).unwrap_err();
        assert!(matches!(error, SqlError::QueryTimedOut { .. }), "{error}");
    }

    #[test]
    fn numbers_come_back_as_their_text() {
        let server = MockServer::start();
        let mut session = TdsConnector
            .connect(&login(server.port), CONNECT_TIMEOUT)
            .unwrap();
        assert_eq!(
            session.first_column("SELECT numbers").unwrap(),
            ["1", "-20"]
        );
    }

    #[test]
    fn a_null_or_a_type_without_text_is_an_error_not_debug_output() {
        let server = MockServer::start();
        let mut session = TdsConnector
            .connect(&login(server.port), CONNECT_TIMEOUT)
            .unwrap();
        for query in ["SELECT nulls", "SELECT bytes"] {
            let error = session.first_column(query).unwrap_err();
            assert!(
                matches!(error, SqlError::UnsupportedValue { .. }),
                "{error}"
            );
            assert!(!error.to_string().contains('['), "{error}");
        }
        assert_eq!(
            session.first_column("SELECT numbers").unwrap(),
            ["1", "-20"]
        );
    }

    #[test]
    fn messages_sent_before_an_error_are_printed_too() {
        let server = MockServer::start();
        let mut session = TdsConnector
            .connect(&login(server.port), CONNECT_TIMEOUT)
            .unwrap();
        let (mut out, printed) = output(Verbosity::INFO);
        let error = session
            .query("PRINT 'noted' THEN FAIL", &mut out)
            .unwrap_err();
        assert!(matches!(error, SqlError::Batch(_)), "{error}");
        assert_eq!(printed.text(), "noted\n");
    }

    #[test]
    fn a_runtime_is_left_without_waiting_for_blocking_work() {
        let runtime = BackgroundRuntime::new().unwrap();
        runtime.block_on(async {
            tokio::task::spawn_blocking(|| thread::sleep(Duration::from_secs(5)));
            // Let the blocking thread start.
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        let start = std::time::Instant::now();
        drop(runtime);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    /// What the printed events were written to.
    #[derive(Clone, Default)]
    struct Printed(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl io::Write for Printed {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Connects and runs a batch with the events printed as `verbosity` asks,
    /// with a password and a login name that can be looked for in them.
    fn events_of_a_login(verbosity: Verbosity) -> String {
        let server = MockServer::start();
        let mut login = login(server.port);
        login.username = "login_name_x".to_string();
        login.password = "S3cr3t!Pwd".to_string();
        let printed = Printed::default();
        super::super::trace::printing_events_to(verbosity, printed.clone(), || {
            let mut session = TdsConnector.connect(&login, CONNECT_TIMEOUT).unwrap();
            let (mut out, _) = output(Verbosity::INFO);
            session.query("PRINT 'second'", &mut out).unwrap();
        });
        let text = String::from_utf8(printed.0.lock().unwrap().clone()).unwrap();
        // Whatever is printed, the password is not in it.
        assert!(!text.contains("S3cr3t!Pwd"), "{text}");
        text
    }

    #[test]
    fn verbosity_four_prints_nothing_of_the_driver_and_never_the_password() {
        let text = events_of_a_login(Verbosity::TRACE);
        // Our own lines, and none of the driver's: it dumps the login packet,
        // whose password is only obfuscated.
        assert!(text.contains("TRACE: Connecting to server"), "{text}");
        for driver in [
            "Packet content",
            "Sending packet",
            "Received token",
            "Login Server name",
        ] {
            assert!(!text.contains(driver), "{text}");
        }
        // Nor the obfuscated form of the password, as the login packet writes
        // it: each character with its nibbles swapped, xor 0xA5, then 0xA5.
        assert!(!text.to_lowercase().contains("90 a5 96 a5"), "{text}");
        assert!(
            text.lines()
                .all(|line| line.starts_with("DEBUG: ") || line.starts_with("TRACE: ")),
            "{text}"
        );
    }

    #[test]
    fn verbosity_three_prints_nothing_of_the_driver() {
        let text = events_of_a_login(Verbosity::DEBUG);
        assert!(!text.contains("Starting connection attempt"), "{text}");
        assert!(!text.contains("Connecting to server"), "{text}");
    }

    #[test]
    fn a_batch_given_longer_than_the_default_is_not_cut_off_at_the_default() {
        let server = MockServer::start();
        let mut session = connect_tds(
            &login(server.port),
            CONNECT_TIMEOUT,
            Duration::from_millis(200),
        )
        .unwrap();
        let (mut out, _) = output(Verbosity::INFO);
        // The batch takes two seconds, ten times the session's own limit.
        session
            .query_within("SELECT slow", &mut out, Duration::from_secs(20))
            .unwrap();
        let error = session
            .query_within("SELECT slow", &mut out, Duration::from_millis(100))
            .unwrap_err();
        assert!(
            matches!(error, SqlError::QueryTimedOut { after } if after == Duration::from_millis(100)),
            "{error}"
        );
    }

    #[test]
    fn the_login_leaves_the_password_out_of_debug() {
        assert!(!format!("{:?}", login(1433)).contains("not-a-real-password"));
    }

    #[test]
    fn the_connection_logs_in_without_requiring_encryption_and_trusts_the_certificate() {
        let context = client_context(&login(1433), CONNECT_TIMEOUT);
        assert_eq!(
            context.encryption_options.mode,
            EncryptionSetting::PreferOff
        );
        assert!(context.encryption_options.trust_server_certificate);
        assert_eq!(context.application_name, "sqlcmd");
        assert_eq!(context.database, "master");
    }

    #[test]
    fn the_providers_deadlines_leave_the_callers_deadline_to_end_the_attempt() {
        // The provider gets a second more than the caller does, so that the
        // caller's deadline, whose error says it timed out, is the one to
        // pass first.
        let context = client_context(&login(1433), Duration::from_secs(30));
        assert_eq!(context.connect_timeout, 31);
        assert_eq!(context.login_timeout, Some(31));
        let context = client_context(&login(1433), Duration::from_millis(200));
        assert_eq!(context.login_timeout, Some(2));
        let context = client_context(&login(1433), Duration::from_millis(2500));
        assert_eq!(context.login_timeout, Some(4));
    }

    #[test]
    fn a_session_cut_off_says_how_long_the_batch_that_was_cut_off_was_given() {
        let server = MockServer::start();
        let mut session = connect_tds(
            &login(server.port),
            CONNECT_TIMEOUT,
            Duration::from_secs(20),
        )
        .unwrap();
        let (mut out, _) = output(Verbosity::INFO);
        session
            .query_within("SELECT slow", &mut out, Duration::from_millis(150))
            .unwrap_err();
        // Not the session's own limit.
        let error = session.query("PRINT 'second'", &mut out).unwrap_err();
        assert!(
            matches!(error, SqlError::QueryTimedOut { after } if after == Duration::from_millis(150)),
            "{error}"
        );
    }

    #[test]
    fn what_cannot_be_read_as_text_is_named_by_its_type_only() {
        assert_eq!(type_name(&ColumnValues::Null), "Null");
        assert_eq!(type_name(&ColumnValues::Bytes(vec![0; 1 << 20])), "Bytes");
        assert!(matches!(
            column_text(&ColumnValues::Bytes(vec![1, 2])),
            Err(SqlError::UnsupportedValue { column_type }) if column_type == "Bytes"
        ));
    }
}
