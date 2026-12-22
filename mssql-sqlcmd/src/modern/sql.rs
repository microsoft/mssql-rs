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
    #[error("unable to start the runtime that talks to SQL Server: {0}")]
    Runtime(#[source] io::Error),

    #[error("unable to connect to {server}: {source}")]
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
    /// sqlcmd does. The batches the modern commands run return no rows.
    fn query(&mut self, text: &str, out: &mut Output) -> Result<(), SqlError>;

    /// Runs `text` as one batch and returns the first column of every row it
    /// returns, as text.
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
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(SqlError::Runtime)?;
    let server = format!("tcp:{},{}", login.address, login.port);
    tracing::trace!("Connecting to server {server}");
    let provider = TdsConnectionProvider::new();
    let connecting = provider.create_client(client_context(login), &server, None);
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
        runtime,
        client,
        query_timeout,
        broken: false,
    }))
}

/// How go-sqlcmd connects when it is not asked to encrypt: the login is
/// encrypted, and so is the rest when the server insists, with whatever
/// certificate a container's SQL Server made for itself.
fn client_context(login: &SqlLogin) -> ClientContext {
    let mut context = ClientContext::default();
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

struct TdsSession {
    runtime: Runtime,
    client: TdsClient,
    query_timeout: Duration,
    /// A batch timed out, so the connection is in the middle of something.
    broken: bool,
}

impl TdsSession {
    /// What a batch that was given the query timeout came to. A session that
    /// was cut off is not used again.
    fn finish<T>(
        &mut self,
        finished: Result<Result<T, Error>, tokio::time::error::Elapsed>,
    ) -> Result<T, SqlError> {
        match finished {
            Ok(result) => result.map_err(SqlError::from),
            Err(_) => {
                self.broken = true;
                Err(SqlError::QueryTimedOut {
                    after: self.query_timeout,
                })
            }
        }
    }

    fn check_usable(&self) -> Result<(), SqlError> {
        if self.broken {
            return Err(SqlError::QueryTimedOut {
                after: self.query_timeout,
            });
        }
        Ok(())
    }
}

impl SqlSession for TdsSession {
    fn query(&mut self, text: &str, out: &mut Output) -> Result<(), SqlError> {
        self.check_usable()?;
        // Only what kind of statement it is: a batch can carry a password.
        let kind: Vec<&str> = text.split_whitespace().take(2).collect();
        tracing::trace!(
            "Running a {} batch of {} characters",
            kind.join(" "),
            text.len()
        );
        let finished = self.runtime.block_on(async {
            tokio::time::timeout(
                self.query_timeout,
                Box::pin(run_batch(&mut self.client, text, out)),
            )
            .await
        });
        self.finish(finished)
    }

    fn first_column(&mut self, text: &str) -> Result<Vec<String>, SqlError> {
        self.check_usable()?;
        let finished = self.runtime.block_on(async {
            tokio::time::timeout(
                self.query_timeout,
                Box::pin(read_first_column(&mut self.client, text)),
            )
            .await
        });
        self.finish(finished)
    }
}

impl Drop for TdsSession {
    fn drop(&mut self) {
        if self.broken {
            return;
        }
        let _ = self.runtime.block_on(async {
            tokio::time::timeout(CLOSE_TIMEOUT, self.client.close_connection()).await
        });
    }
}

/// Runs the batch to its end and collects the first column of its rows.
async fn read_first_column(client: &mut TdsClient, text: &str) -> Result<Vec<String>, Error> {
    let mut values = Vec::new();
    let mut result = client.execute(text.to_string(), ()).await?;
    loop {
        if matches!(result, StatementResult::Rows) {
            while let Some(row) = client.next_row().await? {
                match row.first() {
                    Some(ColumnValues::String(text)) => values.push(text.to_utf8_string()),
                    Some(other) => values.push(format!("{other:?}")),
                    None => {}
                }
            }
        }
        if matches!(result, StatementResult::End) {
            return Ok(values);
        }
        result = client.advance().await?;
    }
}

/// Runs the batch to its end, printing the messages the server sends and
/// discarding any rows.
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
    fn messages_the_server_sends_are_printed_as_they_arrive() {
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
    fn the_login_leaves_the_password_out_of_debug() {
        assert!(!format!("{:?}", login(1433)).contains("not-a-real-password"));
    }

    #[test]
    fn the_connection_logs_in_without_requiring_encryption_and_trusts_the_certificate() {
        let context = client_context(&login(1433));
        assert_eq!(
            context.encryption_options.mode,
            EncryptionSetting::PreferOff
        );
        assert!(context.encryption_options.trust_server_certificate);
        assert_eq!(context.application_name, "sqlcmd");
        assert_eq!(context.database, "master");
    }
}
