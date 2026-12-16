// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Running T-SQL on the SQL Server in a container.

use std::io;

use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
use mssql_tds::connection::tds_client::{ResultSet, StatementResult, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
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
}

pub trait SqlConnector {
    fn connect(&self, login: &SqlLogin) -> Result<Box<dyn SqlSession>, SqlError>;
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
        tracing::trace!("Running query: {text}");
        self.runtime
            .block_on(Box::pin(run_batch(&mut self.client, text, out)))
            .map_err(SqlError::from)
    }
}

impl Drop for TdsSession {
    fn drop(&mut self) {
        let _ = self.runtime.block_on(self.client.close_connection());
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
