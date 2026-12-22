// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Running T-SQL on the SQL Server in a container.

use std::io;
use std::thread;
use std::time::Duration;

use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
use mssql_tds::connection::tds_client::{ResultSet, StatementResult, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::error::Error;
use tokio::runtime::{Builder, Runtime};

use super::output::Output;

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

    /// SQL Server rejected a batch, or the connection failed while it ran.
    #[error("{0}")]
    Batch(#[from] Error),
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
    fn connect(&self, login: &SqlLogin) -> Result<Box<dyn SqlSession>, SqlError>;
}

/// How long to wait between two attempts to log in to a server that was just
/// started, which takes a while to accept logins.
pub(super) const CONNECT_PAUSE: Duration = if cfg!(test) {
    Duration::from_millis(1)
} else {
    Duration::from_secs(2)
};

/// A session on a server that may still be starting: the login is tried again
/// after a pause, up to `attempts` times in all, for as long as the server does
/// not answer. A server that answers refusing the login is not told apart from
/// one that has not started: until it is up, it says no either way.
///
/// `between` is called after each failed attempt, with the number of attempts
/// made so far, and ends the wait by returning an error.
pub(super) fn connect_when_ready<E: From<SqlError>>(
    connector: &dyn SqlConnector,
    login: &SqlLogin,
    attempts: u32,
    mut between: impl FnMut(u32) -> Result<(), E>,
) -> Result<Box<dyn SqlSession>, E> {
    let mut attempt = 1;
    loop {
        match connector.connect(login) {
            Err(SqlError::Connect { .. }) if attempt < attempts => {
                between(attempt)?;
                attempt += 1;
                thread::sleep(CONNECT_PAUSE);
            }
            result => return result.map_err(E::from),
        }
    }
}

/// Connects with `mssql-tds`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TdsConnector;

impl SqlConnector for TdsConnector {
    fn connect(&self, login: &SqlLogin) -> Result<Box<dyn SqlSession>, SqlError> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(SqlError::Runtime)?;
        let server = format!("tcp:{},{}", login.address, login.port);
        tracing::trace!("Connecting to server {server}");
        let client = runtime
            .block_on(Box::pin(TdsConnectionProvider::new().create_client(
                client_context(login),
                &server,
                None,
            )))
            .map_err(|source| SqlError::Connect {
                server: server.clone(),
                source,
            })?;
        Ok(Box::new(TdsSession { runtime, client }))
    }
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
}

impl SqlSession for TdsSession {
    fn query(&mut self, text: &str, out: &mut Output) -> Result<(), SqlError> {
        // Only what kind of statement it is: a batch can carry a password.
        let kind: Vec<&str> = text.split_whitespace().take(2).collect();
        tracing::trace!(
            "Running a {} batch of {} characters",
            kind.join(" "),
            text.len()
        );
        self.runtime
            .block_on(Box::pin(run_batch(&mut self.client, text, out)))
            .map_err(SqlError::from)
    }

    fn first_column(&mut self, text: &str) -> Result<Vec<String>, SqlError> {
        self.runtime
            .block_on(Box::pin(read_first_column(&mut self.client, text)))
            .map_err(SqlError::from)
    }
}

impl Drop for TdsSession {
    fn drop(&mut self) {
        let _ = self.runtime.block_on(self.client.close_connection());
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
        let mut session = TdsConnector.connect(&login(server.port)).unwrap();
        let (mut out, printed) = output(Verbosity::INFO);
        session.query("PRINT 'second'", &mut out).unwrap();
        session.query("PRINT 'restored'", &mut out).unwrap();
        // Each batch ran, in order, and the same session took the next.
        assert_eq!(printed.text(), "second\nrestored\n");
    }

    #[test]
    fn the_first_column_of_every_row_comes_back_as_text() {
        let server = MockServer::start();
        let mut session = TdsConnector.connect(&login(server.port)).unwrap();
        assert_eq!(
            session.first_column("SELECT name FROM databases").unwrap(),
            ["Sales", "Ünïcode"]
        );
    }

    #[test]
    fn messages_the_server_sends_are_printed_as_they_arrive() {
        let server = MockServer::start();
        let mut session = TdsConnector.connect(&login(server.port)).unwrap();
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
        let Err(error) = TdsConnector.connect(&login(port)) else {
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
