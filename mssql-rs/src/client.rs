// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
// Portions derived from saurabh500/mssql-tiberius-bridge (MIT).

//! SQL Server client with tiberius-compatible query methods.
//!
//! The [`Client`] wraps `mssql-tds`'s `TdsClient` and provides the familiar
//! tiberius API: [`simple_query`](Client::simple_query),
//! [`query`](Client::query) with positional parameters, and
//! [`execute`](Client::execute) for DML.

use mssql_tds::connection::tds_client::{ResultSet, StatementResult, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::message::transaction_management::TransactionIsolationLevel;
use std::borrow::Cow;
use std::sync::Arc;

use futures_core::Stream;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::operation::{Operation, ensure_usable};
use crate::query::{ExecuteResult, QueryResult, ToSql, build_params_with_string_encoding};

/// Isolation requested by [`Client::begin_transaction_with_isolation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IsolationLevel {
    /// Keep the current session isolation (normally read committed on a new connection).
    Unspecified,
    /// Permit dirty reads.
    ReadUncommitted,
    /// Read only committed data.
    ReadCommitted,
    /// Prevent changes to rows already read until the transaction ends.
    RepeatableRead,
    /// Prevent changes to rows and key ranges already read until the transaction ends.
    Serializable,
    /// Read a transaction-level snapshot; requires snapshot isolation on the database.
    Snapshot,
}

impl IsolationLevel {
    fn into_native(self) -> TransactionIsolationLevel {
        match self {
            Self::Unspecified => TransactionIsolationLevel::NoChange,
            Self::ReadUncommitted => TransactionIsolationLevel::ReadUncommitted,
            Self::ReadCommitted => TransactionIsolationLevel::ReadCommitted,
            Self::RepeatableRead => TransactionIsolationLevel::RepeatableRead,
            Self::Serializable => TransactionIsolationLevel::Serializable,
            Self::Snapshot => TransactionIsolationLevel::Snapshot,
        }
    }
}

/// SQL Server's identifier limit for savepoint names (error 103 beyond it).
/// Mirrors `mssql-tds`'s private transaction-name limit so invalid names fail
/// before the unread-result drain; a unit test pins the two together.
const MAX_SAVEPOINT_NAME_UTF16_UNITS: usize = 32;

/// Rejects names before any I/O. An empty `XACT_NAME` on `TM_ROLLBACK_XACT`
/// rolls back the whole transaction, and `TM_SAVE_XACT` requires a nonempty
/// name (MS-TDS 2.2.6.9).
fn validate_savepoint_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::Tds(mssql_tds::error::Error::UsageError(
            "Savepoint name must not be empty".into(),
        )));
    }
    let units = name.encode_utf16().count();
    if units > MAX_SAVEPOINT_NAME_UTF16_UNITS {
        return Err(Error::Tds(mssql_tds::error::Error::UsageError(format!(
            "Savepoint name is {units} UTF-16 code units; the maximum is {MAX_SAVEPOINT_NAME_UTF16_UNITS}"
        ))));
    }
    Ok(())
}

/// An async SQL Server client with tiberius-style query methods.
///
/// `Client` owns a single TCP connection to SQL Server. It is **not** `Clone`
/// or `Sync` — for concurrent access, use a connection pool via [`TdsManager`](crate::TdsManager).
///
/// # Cancellation safety
///
/// Dropping an in-flight driver operation (for example, when
/// `tokio::time::timeout` expires) marks this connection dead. Subsequent driver
/// operations fail immediately with [`Error::Tds`] wrapping
/// [`mssql_tds::error::Error::ConnectionClosed`], without sending or draining
/// anything. Drop the client and reconnect; [`TdsManager`](crate::TdsManager)
/// discards dead connections on recycle. [`is_connection_dead`](Self::is_connection_dead)
/// observes this state without I/O.
///
/// This applies to queries, execution, transactions, prepared statements, and bulk
/// sends, including response collection and cleanup. Unpolled futures and
/// unused bulk builders do not affect the connection. [`ping`](Self::ping) only
/// checks cached health and completes on its first poll. For wire streams, dropping
/// between reads remains safe: the next operation drains unread results.
/// Dropping a stream while its I/O is pending marks the connection dead.
/// With the `Stream`-based APIs, dropping only a pending `next()` future leaves
/// the stream's internal future intact; the retained stream can be resumed.
/// Dropping a pending [`BatchStream::next_item`](crate::BatchStream::next_item)
/// instead retires the connection. Buffered [`QueryResult`] streams do not
/// perform I/O and are unaffected.
///
/// Cancellation does **not** guarantee that SQL Server stopped the request or
/// rolled back its effects. No SQL is retried, and no async cleanup is run from
/// `Drop`. Completed errors keep the native driver's liveness classification;
/// ordinary drained SQL errors do not by themselves kill a connection.
/// [`reset_session`](Self::reset_session) is stricter: any failed or cancelled
/// reset retires the connection rather than leaving a partially cleaned session.
///
/// Native cooperative cancellation through `ExecuteOptions` is different: the
/// native operation must keep being polled to finish its ATTENTION cleanup.
/// Direct operations through [`inner_mut`](Self::inner_mut) bypass the driver's
/// guards; see that method's safety contract.
///
/// # Transaction drain errors
///
/// The transaction methods drain unread results before sending a request. If
/// the drain returns an error, the request is not sent. If the session survives
/// that drain failure, any transaction still active after the previous statement
/// remains open.
///
/// An unread SQL error comes from the previous statement, not the new request.
/// A fatal SQL error (severity 20 or higher) retires the connection. Check
/// [`is_connection_dead`](Self::is_connection_dead) before reusing the client.
/// See the [Tiberius compatibility guide](https://github.com/microsoft/mssql-rs/blob/main/mssql-rs/docs/data-api-compatibility.md#transactions).
///
/// # Transaction deadlines
///
/// The transaction methods have no built-in deadline or per-call timeout option.
/// If an external timeout drops an in-flight call, the connection is retired
/// and the outcome of the begin, commit, rollback, or save may be unknown.
///
/// # Example
///
/// ```rust,no_run
/// use mssql_rs::{Client, Config, AuthMethod};
///
/// # async fn example() -> mssql_rs::Result<()> {
/// let mut cfg = Config::new();
/// cfg.host("localhost").authentication(AuthMethod::sql_server("sa", std::env::var("SQL_PASSWORD").expect("set SQL_PASSWORD"))).trust_cert();
///
/// let mut client = Client::connect(&cfg).await?;
/// let rows = client.simple_query("SELECT 1 AS n").await?.into_first_result();
/// assert_eq!(rows[0].get::<i32, _>("n"), Some(1));
/// # Ok(())
/// # }
/// ```
pub struct Client {
    inner: TdsClient,
    send_string_parameters_as_unicode: bool,
    prepared_session: Arc<()>,
}

// An interrupted reset must never leave a reusable, partially cleaned session.
struct SessionReset<'a> {
    inner: &'a mut TdsClient,
    complete: bool,
}

impl Drop for SessionReset<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.inner.mark_connection_dead();
        }
    }
}

impl Client {
    /// Connect to SQL Server using the given [`Config`].
    ///
    /// Establishes a TCP connection, performs TLS negotiation (if configured),
    /// and authenticates. The TCP transport is managed internally — unlike
    /// tiberius, you don't need to create a `TcpStream` yourself.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] if the connection fails (DNS resolution,
    /// TCP timeout, TLS handshake, authentication failure, invalid configuration,
    /// etc.).
    pub async fn connect(config: &Config) -> Result<Self> {
        config.validate()?;
        let ctx = config.to_client_context();
        let datasource = config.datasource_string();
        let provider = TdsConnectionProvider {};
        let client = provider
            .create_client(ctx, &datasource, None)
            .await
            .map_err(Error::Tds)?;
        Ok(Client {
            inner: client,
            send_string_parameters_as_unicode: config.string_parameters_as_unicode(),
            prepared_session: Arc::new(()),
        })
    }

    /// Return whether the driver has observed the connection to be dead.
    ///
    /// This performs no I/O. A `false` result does not prove that an idle
    /// connection is still responsive. [`ping`](Self::ping) uses this same
    /// cached status; a query or [`reset_session`](Self::reset_session) is
    /// needed to verify a server round trip. A known-dead client must be discarded.
    pub fn is_connection_dead(&self) -> bool {
        self.inner.is_connection_dead()
    }

    /// Reset and validate this session without closing its physical connection.
    ///
    /// Drains any outstanding query, then sends the native TDS `RESETCONNECTION`
    /// flag on a batch that restores `READ COMMITTED` transaction isolation.
    /// The reset rolls back open transactions and clears temporary tables and
    /// session settings; the driver verifies the server's acknowledgement.
    /// Isolation is set explicitly because SQL Server reset does not restore it.
    ///
    /// Prepared statements created before this call become invalid and must be
    /// prepared again. The carrying batch produces no rows and replaces a
    /// separate ping, so normal recycling needs only one round trip.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] if the connection is known dead, draining fails,
    /// or the reset/baseline batch fails. A failed or cancelled reset marks the
    /// connection dead so it cannot be recycled in an unknown session state.
    pub async fn reset_session(&mut self) -> Result<()> {
        self.ensure_usable()?;

        self.prepared_session = Arc::new(());
        let mut reset = SessionReset {
            inner: &mut self.inner,
            complete: false,
        };
        reset.inner.close_query().await?;
        reset.inner.prepare_reset_connection(false);
        reset
            .inner
            .execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED".into(), ())
            .await?;
        reset.inner.close_query().await?;
        reset.complete = true;
        Ok(())
    }

    /// Check whether the connection is not known to be dead.
    ///
    /// Uses [`is_connection_dead`](Self::is_connection_dead) without sending
    /// SQL or consuming outstanding results. Success means the driver has not
    /// observed a failure, not that the server is currently responsive: a
    /// connection that silently failed while idle may fail on its next operation.
    /// The async signature is retained for compatibility.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] containing
    /// [`ConnectionClosed`](mssql_tds::error::Error::ConnectionClosed) if the
    /// driver has marked the connection dead.
    pub async fn ping(&mut self) -> Result<()> {
        self.ensure_usable()
    }

    pub(crate) fn ensure_usable(&self) -> Result<()> {
        ensure_usable(&self.inner)
    }

    /// Execute a raw SQL query without parameters.
    ///
    /// Mirrors tiberius' `simple_query`. The SQL is sent as a TDS SQL Batch
    /// (not parameterized). Use [`query`](Self::query) for parameterized queries.
    ///
    /// Returns a [`QueryResult`] that can be consumed with
    /// [`into_first_result()`](QueryResult::into_first_result) or
    /// [`into_results()`](QueryResult::into_results).
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # async fn example(client: &mut mssql_rs::Client) -> mssql_rs::Result<()> {
    /// let rows = client
    ///     .simple_query("SELECT name FROM sys.databases")
    ///     .await?
    ///     .into_first_result();
    /// for row in &rows {
    ///     println!("{}", row.get::<&str, _>("name").unwrap());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] on SQL errors or connection issues.
    pub async fn simple_query(&mut self, sql: impl Into<String>) -> Result<QueryResult> {
        let sql = sql.into();
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await.map_err(Error::Tds)?;
            operation.execute(sql, ()).await.map_err(Error::Tds)?;
            Self::collect_results(&mut operation).await
        }
        .await;
        operation.complete(result)
    }

    /// Execute a parameterized query with positional `@P1, @P2, ...` parameters.
    ///
    /// Mirrors tiberius' `query`. Parameters are bound via `sp_executesql`,
    /// which provides plan caching and SQL injection protection.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # async fn example(client: &mut mssql_rs::Client) -> mssql_rs::Result<()> {
    /// let rows = client
    ///     .query("SELECT @P1 AS a, @P2 AS b", &[&42i32, &"hello"])
    ///     .await?
    ///     .into_first_result();
    /// assert_eq!(rows[0].get::<i32, _>("a"), Some(42));
    /// assert_eq!(rows[0].get::<&str, _>("b"), Some("hello"));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`Error::Conversion`] for invalid parameters and [`Error::Tds`]
    /// for SQL errors, parameter binding failures, or connection issues.
    pub async fn query(
        &mut self,
        sql: impl Into<String>,
        params: &[&dyn ToSql],
    ) -> Result<QueryResult> {
        let sql = sql.into();

        if params.is_empty() {
            return self.simple_query(sql).await;
        }

        let rpc_params =
            build_params_with_string_encoding(params, self.send_string_parameters_as_unicode)?;
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await.map_err(Error::Tds)?;
            operation
                .execute_sp_executesql(sql, rpc_params, ())
                .await
                .map_err(Error::Tds)?;
            Self::collect_results(&mut operation).await
        }
        .await;
        operation.complete(result)
    }

    /// Execute a DML statement and return row counts.
    ///
    /// Use for INSERT, UPDATE, DELETE, or any statement where you need
    /// the affected row count rather than result rows.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Conversion`] for invalid parameters and [`Error::Tds`]
    /// for SQL errors or connection issues.
    pub async fn execute(
        &mut self,
        sql: impl Into<String>,
        params: &[&dyn ToSql],
    ) -> Result<ExecuteResult> {
        let sql = sql.into();
        let rpc_params = if params.is_empty() {
            None
        } else {
            Some(build_params_with_string_encoding(
                params,
                self.send_string_parameters_as_unicode,
            )?)
        };
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await.map_err(Error::Tds)?;
            let result = match rpc_params {
                None => operation.execute(sql, ()).await.map_err(Error::Tds)?,
                Some(rpc_params) => operation
                    .execute_sp_executesql(sql, rpc_params, ())
                    .await
                    .map_err(Error::Tds)?,
            };
            Self::collect_execute_results(&mut operation, result).await
        }
        .await;
        operation.complete(result)
    }

    /// Begin a transaction using the current session isolation level.
    ///
    /// Drains unread results before sending the request. Finish the transaction
    /// explicitly with [`Self::commit_transaction`] or [`Self::rollback_transaction`].
    /// See [drain errors](Self#transaction-drain-errors) and
    /// [transaction deadlines](Self#transaction-deadlines).
    pub async fn begin_transaction(&mut self) -> Result<()> {
        self.begin_transaction_with_isolation(IsolationLevel::Unspecified)
            .await
    }

    /// Begin a transaction with the requested isolation level.
    ///
    /// Like [`Self::begin_transaction`], this drains any unread results first.
    /// See [drain errors](Self#transaction-drain-errors) and
    /// [transaction deadlines](Self#transaction-deadlines).
    pub async fn begin_transaction_with_isolation(&mut self, level: IsolationLevel) -> Result<()> {
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await?;
            operation.begin_transaction(level.into_native(), None).await
        }
        .await;
        operation.complete(result.map_err(Error::Tds))
    }

    /// Commit the current transaction after draining any unread results.
    ///
    /// The request is never retried on another session.
    /// See [drain errors](Self#transaction-drain-errors) and
    /// [transaction deadlines](Self#transaction-deadlines).
    pub async fn commit_transaction(&mut self) -> Result<()> {
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await?;
            operation.commit_transaction(None, None).await
        }
        .await;
        operation.complete(result.map_err(Error::Tds))
    }

    /// Roll back the current transaction after draining any unread results.
    ///
    /// The request is never retried on another session.
    /// See [drain errors](Self#transaction-drain-errors) and
    /// [transaction deadlines](Self#transaction-deadlines).
    pub async fn rollback_transaction(&mut self) -> Result<()> {
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await?;
            operation.rollback_transaction(None, None).await
        }
        .await;
        operation.complete(result.map_err(Error::Tds))
    }

    /// Create a named savepoint in the current transaction.
    ///
    /// Undo work done after it with [`Self::rollback_to_savepoint`]; the
    /// transaction stays open. The name is sent in a Transaction Manager
    /// request, never interpolated into SQL, so quotes and brackets are kept
    /// as written. Names must be nonempty and at most 32 UTF-16 code units;
    /// other names are rejected before unread results are drained. SQL Server
    /// compares names using the current database's collation, so a
    /// case-insensitive database matches `sp` and `SP`; reuse the exact name to
    /// stay portable. Reusing a name creates another savepoint that a rollback
    /// reaches first. See [drain errors](Self#transaction-drain-errors) and
    /// [transaction deadlines](Self#transaction-deadlines).
    ///
    /// # Errors
    ///
    /// All errors are [`Error::Tds`]. An invalid name yields
    /// [`UsageError`](mssql_tds::error::Error::UsageError) without any I/O.
    /// Otherwise the method returns the dead-connection, drain, or I/O error
    /// unchanged, or [`SqlServerError`](mssql_tds::error::Error::SqlServerError)
    /// from the server. Saving outside a transaction fails with SQL Server
    /// error 628 and leaves the connection usable.
    pub async fn save_transaction<'a>(&mut self, name: impl Into<Cow<'a, str>>) -> Result<()> {
        let name = name.into();
        validate_savepoint_name(&name)?;
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await?;
            operation.save_transaction(name.into_owned()).await
        }
        .await;
        operation.complete(result.map_err(Error::Tds))
    }

    /// Roll back work done after the named savepoint, keeping the transaction open.
    ///
    /// Uses a Transaction Manager rollback request that carries the name. The
    /// transaction can still be committed or fully rolled back afterwards.
    /// The rollback also removes the named savepoint and any created after it,
    /// so rolling back to it again needs another [`Self::save_transaction`].
    /// If the name was reused, each rollback removes the latest savepoint with
    /// that name, and the next one reaches the earlier savepoint; once none
    /// remain, SQL Server returns error 6401, unless the name also matches the
    /// enclosing transaction, which then rolls back entirely, as described
    /// below.
    /// Unread results are drained first. Savepoint names follow the rules of
    /// [`Self::save_transaction`], including collation-based matching, and an
    /// empty name is rejected rather than sent, because SQL Server treats it as
    /// a full rollback. See [drain errors](Self#transaction-drain-errors) and
    /// [transaction deadlines](Self#transaction-deadlines).
    ///
    /// **SQL Server also accepts the name of the enclosing transaction** (for
    /// example, from `BEGIN TRANSACTION name`) and, when no savepoint with that
    /// name remains, rolls back the *entire* transaction. The protocol has no
    /// way to prevent this. Unlike savepoint names, the transaction's name
    /// matches only in the exact case, even on a case-insensitive database;
    /// any other case returns error 6401. When a transaction was active before
    /// the call and none is active after it, this method returns an error
    /// rather than `Ok`. That error means the rollback already happened: all of
    /// the transaction's work was undone and no transaction remains. Do not
    /// retry it as a savepoint rollback. SqlClient's
    /// `SqlTransaction.Rollback(string)` instead treats the transaction's name
    /// as an ordinary full rollback; this method is for savepoints only.
    ///
    /// When `client` has no active transaction, this example commits only id 1.
    /// Inside an outer transaction, the commit only decrements `@@TRANCOUNT`,
    /// so id 1 stays uncommitted until the outer transaction commits.
    ///
    /// ```rust,no_run
    /// # async fn example(client: &mut mssql_rs::Client) -> mssql_rs::Result<()> {
    /// client.begin_transaction().await?;
    /// client.execute("INSERT INTO items (id) VALUES (1)", &[]).await?;
    /// client.save_transaction("before_second").await?;
    /// client.execute("INSERT INTO items (id) VALUES (2)", &[]).await?;
    /// client.rollback_to_savepoint("before_second").await?;
    /// client.commit_transaction().await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// All errors are [`Error::Tds`]. An invalid name yields
    /// [`UsageError`](mssql_tds::error::Error::UsageError) without any I/O, and
    /// a rollback that ended the entire transaction, as described above, also
    /// yields `UsageError`. `UsageError` alone doesn't say which state you are
    /// in: it also comes from a protocol failure while draining unread results,
    /// which sends no rollback and retires the connection, and from an invalid
    /// name, which leaves the transaction untouched. Check
    /// [`Self::is_connection_dead`] first and discard a dead connection; on a
    /// live one, `SELECT @@TRANCOUNT` shows whether a transaction remains.
    /// Other dead-connection, drain, or I/O errors are returned unchanged, as
    /// is [`SqlServerError`](mssql_tds::error::Error::SqlServerError) from the
    /// server: 3903 outside a transaction, or 6401 for an unknown or
    /// already-rolled-back savepoint (including a case mismatch on a
    /// case-sensitive database). With the default `XACT_ABORT OFF`, the
    /// transaction is still active after 6401. With `XACT_ABORT ON`, SQL Server
    /// rolls back the entire transaction and this method still returns the
    /// 6401 error; check `@@TRANCOUNT` before continuing. Both server errors
    /// leave the connection usable.
    pub async fn rollback_to_savepoint<'a>(&mut self, name: impl Into<Cow<'a, str>>) -> Result<()> {
        let name = name.into();
        validate_savepoint_name(&name)?;
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await.map_err(Error::Tds)?;
            // Snapshot after draining: unread results can begin or end a transaction.
            let was_active = operation.has_active_transaction();
            operation
                .rollback_transaction(Some(name.into_owned()), None)
                .await
                .map_err(Error::Tds)?;
            if was_active && !operation.has_active_transaction() {
                return Err(Error::Tds(mssql_tds::error::Error::UsageError(
                    "SQL Server rolled back the entire transaction instead of rolling back to a \
                     savepoint; the name matched the transaction. No transaction is active."
                        .into(),
                )));
            }
            Ok(())
        }
        .await;
        operation.complete(result)
    }

    /// Execute a parameterized query and return rows as a true wire-level
    /// stream — each `.next().await` pulls the next row from the network
    /// without buffering the rest of the result set.
    ///
    /// Mirrors tiberius' `Client::query(...).await?.into_row_stream()`
    /// behavior; rows from multiple result sets are flattened in order.
    ///
    /// Use this for memory-bounded processing of large result sets
    /// (e.g., the windmill MSSQL → S3 export path). For small result
    /// sets, [`query`](Self::query) is more ergonomic.
    ///
    /// # Lifetime
    ///
    /// The returned stream borrows `&mut self` for its lifetime. You must
    /// fully consume the stream (or drop it) before issuing another query
    /// on the same `Client`.
    ///
    /// Dropping between yielded rows preserves reuse; dropping while the stream
    /// is suspended in I/O marks the connection dead. A cancelled `next()` can
    /// be retried if the stream itself is retained. See [`Client`]'s cancellation
    /// safety contract.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use mssql_rs::Client;
    /// use futures_util::StreamExt;
    ///
    /// # async fn ex(client: &mut Client) -> mssql_rs::Result<()> {
    /// let mut s = client.query_streamed("SELECT @P1 AS n", &[&1i32]);
    /// while let Some(row) = s.next().await {
    ///     println!("{:?}", row?.get::<i32, _>("n"));
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn query_streamed<'a>(
        &'a mut self,
        sql: impl Into<String>,
        params: &[&dyn ToSql],
    ) -> std::pin::Pin<Box<dyn futures_core::Stream<Item = Result<crate::row::Row>> + Send + 'a>>
    {
        let mut items = self.query_compat(sql, params);
        Box::pin(async_stream::try_stream! {
            while let Some(item) = std::future::poll_fn(|cx| {
                std::pin::Pin::new(&mut items).poll_next(cx)
            }).await {
                if let crate::compat::QueryItem::Row(row) = item? {
                    yield row;
                }
            }
        })
    }

    /// Execute a parameterized query as Tiberius-compatible metadata and row items.
    pub fn query_compat<'a>(
        &'a mut self,
        sql: impl Into<String>,
        params: &[&dyn ToSql],
    ) -> crate::compat::QueryStream<'a> {
        let sql = sql.into();
        let rpc_params = if params.is_empty() {
            Ok(None)
        } else {
            build_params_with_string_encoding(params, self.send_string_parameters_as_unicode)
                .map(Some)
        };
        let stream = Box::pin(async_stream::try_stream! {
            let rpc_params = rpc_params?;
            let mut operation = Operation::new(&mut self.inner)?;
            let result: Result<()> = async {
                operation.close_query().await.map_err(Error::Tds)?;
                match rpc_params {
                    None => operation.execute(sql, ()).await.map_err(Error::Tds)?,
                    Some(p) => operation.execute_sp_executesql(sql, p, ()).await.map_err(Error::Tds)?,
                };
                Ok(())
            }.await;
            operation.complete(result)?;

            let mut result_index = 0;
            while self.inner.on_rows() || Self::advance_stream(&mut self.inner).await? {
                let schema = crate::row::RowSchema::from_metadata(self.inner.get_metadata());
                yield crate::compat::QueryItem::Metadata(
                    crate::compat::ResultMetadata::new(std::sync::Arc::clone(&schema), result_index)
                );
                let mut writer =
                    crate::row::DriverRowWriter::with_result_index(schema, result_index);
                while {
                    let mut operation = Operation::new(&mut self.inner)?;
                    let result = operation.next_row_into(&mut writer).await.map_err(Error::Tds);
                    operation.complete(result)?
                } {
                    yield crate::compat::QueryItem::Row(writer.take_row());
                }
                result_index += 1;
                if !Self::advance_stream(&mut self.inner).await? {
                    break;
                }
            }
        });
        crate::compat::QueryStream::new(stream)
    }

    /// Raw-batch counterpart of [`query_compat`](Self::query_compat).
    pub fn simple_query_compat<'a>(
        &'a mut self,
        sql: impl Into<String>,
    ) -> crate::compat::QueryStream<'a> {
        self.query_compat(sql, &[])
    }

    /// Streaming counterpart of [`simple_query`](Self::simple_query) — see
    /// [`query_streamed`](Self::query_streamed) for semantics and the
    /// borrow contract.
    pub fn simple_query_streamed<'a>(
        &'a mut self,
        sql: impl Into<String>,
    ) -> std::pin::Pin<Box<dyn futures_core::Stream<Item = Result<crate::row::Row>> + Send + 'a>>
    {
        self.query_streamed(sql, &[])
    }

    /// Stream a raw SQL batch with rowset boundaries and affected-row counts.
    ///
    /// The batch is sent once, on the first
    /// [`next_item`](crate::BatchStream::next_item) call. Statements that report
    /// neither rows, metadata, an affected-row count nor a message may be
    /// skipped, as in native statement navigation (for example, with
    /// `SET NOCOUNT ON`). SELECT row totals are not DML affected-row counts.
    ///
    /// Pass [`ExecuteOptions`](crate::ExecuteOptions) to set a native request
    /// timeout. Use [`BatchStream::cancel`](crate::BatchStream::cancel) to stop
    /// early and wait for bounded ATTENTION cleanup.
    pub fn simple_query_batch<'a>(
        &'a mut self,
        sql: impl Into<String>,
        options: impl Into<crate::ExecuteOptions<'a>>,
    ) -> crate::BatchStream<'a> {
        crate::BatchStream::new(&mut self.inner, sql.into(), options.into())
    }

    /// Begin a bulk insert into `table`.
    ///
    /// Returns a [`BulkInsert`](crate::bulk::BulkInsert) builder. Configure it
    /// with options ([`batch_size`](crate::bulk::BulkInsert::batch_size),
    /// [`table_lock`](crate::bulk::BulkInsert::table_lock),
    /// [`keep_identity`](crate::bulk::BulkInsert::keep_identity), …) then call
    /// [`send`](crate::bulk::BulkInsert::send) to stream the rows.
    ///
    /// See the [`bulk`](crate::bulk) module for an end-to-end example.
    pub fn bulk_insert<'a>(&'a mut self, table: impl Into<String>) -> crate::bulk::BulkInsert<'a> {
        crate::bulk::BulkInsert::new(&mut self.inner, table)
    }

    /// Begin a bulk insert into `table` with explicit destination column names.
    ///
    /// Equivalent to calling [`Client::bulk_insert`] and then
    /// [`map_column_by_ordinal`](crate::bulk::BulkInsert::map_column_by_ordinal)
    /// for each column in order, so source row column 0 lands in `columns[0]`,
    /// row column 1 in `columns[1]`, etc. Names must appear in destination
    /// table order; reordered mappings return an error when sending.
    pub fn bulk_insert_with_columns<'a>(
        &'a mut self,
        table: impl Into<String>,
        columns: &[&str],
    ) -> crate::bulk::BulkInsert<'a> {
        let mut bi = crate::bulk::BulkInsert::new(&mut self.inner, table);
        for (ordinal, dest) in columns.iter().enumerate() {
            bi = bi.map_column_by_ordinal(ordinal, *dest);
        }
        bi
    }

    /// Access the underlying `mssql-tds` [`TdsClient`] for advanced operations.
    ///
    /// Use this escape hatch when you need functionality not yet exposed
    /// by the driver API (e.g., bulk copy, stored procedure output parameters).
    /// Use [`reset_session`](Self::reset_session) for resets so the driver can
    /// also invalidate its prepared-statement handles.
    ///
    /// Direct native operations bypass the driver's dead-state checks and
    /// cancellation guards. If you drop an in-flight native future, call
    /// [`TdsClient::mark_connection_dead`] and discard the client; do not reuse it
    /// or return it to a pool as healthy. Native cooperative cancellation must be
    /// polled through completion to perform cleanup. A known-dead native client
    /// must not be used even if its methods still accept calls.
    pub fn inner_mut(&mut self) -> &mut TdsClient {
        &mut self.inner
    }

    /// Prepare a parameterized statement server-side via `sp_prepare`.
    ///
    /// Returns a [`PreparedStatement`](crate::prepared::PreparedStatement)
    /// handle that can be executed many times via
    /// [`PreparedStatement::query`](crate::prepared::PreparedStatement::query)
    /// or [`PreparedStatement::execute`](crate::prepared::PreparedStatement::execute).
    /// SQL Server manages the underlying plan and may recompile it when needed.
    ///
    /// The `param_types` slice supplies **sample values** whose
    /// [`ToSql`] mapping is used to derive the parameter declaration string
    /// (e.g., `@P1 INT, @P2 NVARCHAR(MAX)`). Their *runtime* values are
    /// not bound — pass placeholders like `&0i32`, `&""`, etc.
    ///
    /// Closes [#56](https://github.com/saurabh500/mssql-tiberius-bridge/issues/56).
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use mssql_rs::{Client, Config, AuthMethod};
    /// # async fn run() -> mssql_rs::Result<()> {
    /// # let mut cfg = Config::new();
    /// # cfg.authentication(AuthMethod::sql_server("sa", std::env::var("SQL_PASSWORD").expect("set SQL_PASSWORD")));
    /// # let mut client = Client::connect(&cfg).await?;
    /// let stmt = client.prepare("SELECT @P1 * @P2 AS p", &[&0i32, &0i32]).await?;
    /// for (a, b) in [(2i32, 3i32), (5, 7)] {
    ///     let rows = stmt.query(&mut client, &[&a, &b]).await?.into_first_result();
    ///     let p: i32 = rows[0].get("p").unwrap();
    ///     println!("{a}*{b} = {p}");
    /// }
    /// stmt.close(&mut client).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`Error::Conversion`] for invalid parameter samples and
    /// [`Error::Tds`] on SQL errors, connection issues, or if the server
    /// returns an unexpected response from `sp_prepare`.
    pub async fn prepare(
        &mut self,
        sql: impl Into<String>,
        param_types: &[&dyn ToSql],
    ) -> Result<crate::prepared::PreparedStatement> {
        let sql = sql.into();
        let declaration = crate::prepared::PreparedStatement::parameter_declaration(
            param_types,
            self.send_string_parameters_as_unicode,
        )?;
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await.map_err(Error::Tds)?;
            crate::prepared::PreparedStatement::prepare(
                &mut operation,
                sql,
                declaration,
                Arc::clone(&self.prepared_session),
            )
            .await
        }
        .await;
        operation.complete(result)
    }

    /// Execute a previously prepared statement and collect all result sets.
    ///
    /// The `params` slice must match (in count and type) the `param_types`
    /// supplied to [`Client::prepare`]. Usually called via
    /// [`PreparedStatement::query`](crate::prepared::PreparedStatement::query).
    pub async fn query_prepared(
        &mut self,
        stmt: &crate::prepared::PreparedStatement,
        params: &[&dyn ToSql],
    ) -> Result<QueryResult> {
        self.ensure_usable()?;
        stmt.validate_session(&self.prepared_session, self.inner.client_connection_id())?;
        let rpc_params = if params.is_empty() {
            None
        } else {
            Some(build_params_with_string_encoding(
                params,
                self.send_string_parameters_as_unicode,
            )?)
        };
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await.map_err(Error::Tds)?;
            operation
                .execute_stored_procedure_on_connection(
                    "sp_execute".into(),
                    Some(stmt.handle_parameter()),
                    rpc_params,
                    (),
                    stmt.connection_id(),
                )
                .await
                .map_err(|error| {
                    if operation.client_connection_id() != stmt.connection_id() {
                        Error::InvalidPreparedStatement
                    } else {
                        Error::Tds(error)
                    }
                })?;
            Self::collect_results(&mut operation).await
        }
        .await;
        operation.complete(result)
    }

    /// Execute a previously prepared DML statement and return row counts.
    ///
    /// Uses the same affected-row counting as [`Client::execute`].
    /// Usually called via
    /// [`PreparedStatement::execute`](crate::prepared::PreparedStatement::execute).
    pub async fn execute_prepared(
        &mut self,
        stmt: &crate::prepared::PreparedStatement,
        params: &[&dyn ToSql],
    ) -> Result<ExecuteResult> {
        self.ensure_usable()?;
        stmt.validate_session(&self.prepared_session, self.inner.client_connection_id())?;
        let rpc_params = if params.is_empty() {
            None
        } else {
            Some(build_params_with_string_encoding(
                params,
                self.send_string_parameters_as_unicode,
            )?)
        };
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await.map_err(Error::Tds)?;
            let result = operation
                .execute_stored_procedure_on_connection(
                    "sp_execute".into(),
                    Some(stmt.handle_parameter()),
                    rpc_params,
                    (),
                    stmt.connection_id(),
                )
                .await
                .map_err(|error| {
                    if operation.client_connection_id() != stmt.connection_id() {
                        Error::InvalidPreparedStatement
                    } else {
                        Error::Tds(error)
                    }
                })?;
            Self::collect_execute_results(&mut operation, result).await
        }
        .await;
        operation.complete(result)
    }

    /// Release a prepared-statement handle via `sp_unprepare`.
    ///
    /// Consumes the [`PreparedStatement`](crate::prepared::PreparedStatement).
    /// Usually called via
    /// [`PreparedStatement::close`](crate::prepared::PreparedStatement::close).
    ///
    /// Dropping the [`Client`] also releases all prepared handles for the
    /// connection, so calling this is optional unless you want to free
    /// server-side memory while keeping the connection alive.
    pub async fn unprepare(&mut self, stmt: crate::prepared::PreparedStatement) -> Result<()> {
        self.ensure_usable()?;
        stmt.validate_session(&self.prepared_session, self.inner.client_connection_id())?;
        let mut operation = Operation::new(&mut self.inner)?;
        let result = async {
            operation.close_query().await.map_err(Error::Tds)?;
            operation
                .execute_stored_procedure_on_connection(
                    "sp_unprepare".into(),
                    Some(stmt.handle_parameter()),
                    None,
                    (),
                    stmt.connection_id(),
                )
                .await
                .map_err(|error| {
                    if operation.client_connection_id() != stmt.connection_id() {
                        Error::InvalidPreparedStatement
                    } else {
                        Error::Tds(error)
                    }
                })?;
            operation.close_query().await.map_err(Error::Tds)
        }
        .await;
        operation.complete(result)
    }

    async fn advance_stream(inner: &mut TdsClient) -> Result<bool> {
        let mut operation = Operation::new(inner)?;
        let result = operation.advance_to_rows().await.map_err(Error::Tds);
        operation.complete(result)
    }

    /// Collect all result sets from the current execution into a [`QueryResult`].
    async fn collect_results(inner: &mut TdsClient) -> Result<QueryResult> {
        let mut result_sets: Vec<Vec<crate::row::Row>> = Vec::new();
        let mut result_index = 0;

        while inner.on_rows() || inner.advance_to_rows().await.map_err(Error::Tds)? {
            let schema = crate::row::RowSchema::from_metadata(inner.get_metadata());
            let mut writer = crate::row::DriverRowWriter::with_result_index(schema, result_index);
            let mut rows: Vec<crate::row::Row> = Vec::new();

            while inner.next_row_into(&mut writer).await.map_err(Error::Tds)? {
                rows.push(writer.take_row());
            }

            result_sets.push(rows);
            result_index += 1;

            if !inner.advance_to_rows().await.map_err(Error::Tds)? {
                break;
            }
        }

        Ok(QueryResult { result_sets })
    }

    async fn collect_execute_results(
        inner: &mut TdsClient,
        mut result: StatementResult,
    ) -> Result<ExecuteResult> {
        let mut counts = Vec::new();
        loop {
            match result {
                StatementResult::Rows => {
                    let mut count = 0;
                    while inner.next_row().await.map_err(Error::Tds)?.is_some() {
                        count += 1;
                    }
                    counts.push(count);
                }
                StatementResult::NoRows { rows_affected } => {
                    if let Some(count) = rows_affected {
                        counts.push(count);
                    }
                }
                StatementResult::End => break,
            }
            result = inner.advance().await.map_err(Error::Tds)?;
        }
        Ok(ExecuteResult { counts })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mssql_tds::test_client_support::{tds_client_from_int_rows, tds_client_from_tokens};

    #[test]
    fn isolation_levels_map_to_transaction_manager_values() {
        // MS-TDS 2.2.6.9, ISOLATION_LEVEL.
        for (level, expected) in [
            (IsolationLevel::Unspecified, 0x00),
            (IsolationLevel::ReadUncommitted, 0x01),
            (IsolationLevel::ReadCommitted, 0x02),
            (IsolationLevel::RepeatableRead, 0x03),
            (IsolationLevel::Serializable, 0x04),
            (IsolationLevel::Snapshot, 0x05),
        ] {
            assert_eq!(level.into_native() as u8, expected, "{level:?}");
        }
    }

    fn client_for_test(inner: TdsClient) -> Client {
        Client {
            inner,
            send_string_parameters_as_unicode: true,
            prepared_session: Arc::new(()),
        }
    }

    mod transactions {
        use super::*;
        use mssql_tds::error::Error as TdsError;
        use mssql_tds::test_client_support::{
            ScriptedToken, col_metadata, done_more, done_no_more, done_select_no_more,
            env_change_begin_transaction, env_change_rollback_transaction, int_columns, order,
            sql_error, tds_client_from_tokens, tds_client_from_tokens_capturing,
            tds_client_from_tokens_gated, tds_client_from_tokens_write_gated,
        };
        use std::sync::Mutex;
        use std::task::Poll;

        // MS-TDS 2.2.6.9 RequestType values.
        const TM_ROLLBACK_XACT: u16 = 8;
        const TM_SAVE_XACT: u16 = 9;
        const TRANSACTION_MANAGER_PACKET: u8 = 0x0E;

        fn is_usage_error(result: &Result<()>) -> bool {
            matches!(result, Err(Error::Tds(TdsError::UsageError(_))))
        }

        /// A client positioned on an unread result whose remaining tokens are
        /// `unread`, followed by `tm_response` for the next request.
        async fn client_with_unread_result(
            unread: Vec<ScriptedToken>,
            tm_response: Vec<ScriptedToken>,
        ) -> (Client, Arc<Mutex<Vec<u8>>>) {
            let mut tokens = vec![col_metadata(int_columns(1))];
            tokens.extend(unread);
            tokens.extend(tm_response);
            let (inner, sent) = tds_client_from_tokens_capturing(tokens);
            let mut client = client_for_test(inner);
            client
                .inner
                .execute("SELECT 1".into(), ())
                .await
                .expect("scripted batch should start");
            (client, sent)
        }

        /// The payloads of captured Transaction Manager packets, after ALL_HEADERS.
        fn transaction_manager_requests(sent: &Mutex<Vec<u8>>) -> Vec<Vec<u8>> {
            let sent = sent.lock().expect("capture lock");
            let mut requests = Vec::new();
            let mut rest = sent.as_slice();
            while let [packet_type, _, hi, lo, ..] = rest {
                let length = usize::from(u16::from_be_bytes([*hi, *lo]));
                let (packet, tail) = rest.split_at(length);
                if *packet_type == TRANSACTION_MANAGER_PACKET {
                    let body = packet.get(8..).expect("TDS header");
                    let headers = u32::from_le_bytes(
                        body.get(..4)
                            .expect("ALL_HEADERS length")
                            .try_into()
                            .expect("four bytes"),
                    );
                    let payload = body.get(headers as usize..).expect("request after headers");
                    requests.push(payload.to_vec());
                }
                rest = tail;
            }
            requests
        }

        fn b_varbyte_name(name: &str) -> Vec<u8> {
            let bytes: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let mut out = vec![u8::try_from(bytes.len()).expect("short name")];
            out.extend(bytes);
            out
        }

        #[test]
        fn savepoint_names_are_limited_by_utf16_code_units() {
            for valid in [
                "a",
                "a]b'c\"[d ;--",
                &"x".repeat(32),
                // Sixteen surrogate pairs: 16 chars, 32 UTF-16 code units.
                &"\u{1F600}".repeat(16),
            ] {
                assert!(validate_savepoint_name(valid).is_ok(), "{valid}");
            }
            for invalid in ["", &"x".repeat(33), &"\u{1F600}".repeat(17)] {
                assert!(
                    is_usage_error(&validate_savepoint_name(invalid)),
                    "{invalid}"
                );
            }
        }

        #[tokio::test]
        async fn facade_limit_matches_the_native_limit() {
            for units in [
                MAX_SAVEPOINT_NAME_UTF16_UNITS,
                MAX_SAVEPOINT_NAME_UTF16_UNITS + 1,
            ] {
                let name = "x".repeat(units);
                let mut native = tds_client_from_tokens(vec![done_no_more()]);
                let native_ok = native.save_transaction(name.clone()).await.is_ok();
                assert_eq!(
                    validate_savepoint_name(&name).is_ok(),
                    native_ok,
                    "{units} units"
                );
                let mut native = tds_client_from_tokens(vec![done_no_more()]);
                let native_rollback_ok = native
                    .rollback_transaction(Some(name.clone()), None)
                    .await
                    .is_ok();
                assert_eq!(
                    validate_savepoint_name(&name).is_ok(),
                    native_rollback_ok,
                    "rollback: {units} units"
                );
            }
        }

        #[tokio::test]
        async fn invalid_names_are_rejected_before_draining_or_sending() {
            let mut client = client_for_test(tds_client_from_int_rows(vec![vec![7]]));
            client
                .inner
                .execute("SELECT 7".into(), ())
                .await
                .expect("scripted query should start");

            assert!(is_usage_error(&client.save_transaction("").await));
            assert!(is_usage_error(&client.rollback_to_savepoint("").await));
            assert!(is_usage_error(
                &client.save_transaction("x".repeat(33)).await
            ));
            assert!(is_usage_error(
                &client.rollback_to_savepoint("x".repeat(33)).await
            ));

            assert!(!client.is_connection_dead());
            let results = Client::collect_results(&mut client.inner)
                .await
                .expect("unread rows should still be readable")
                .into_results();
            let values: Vec<_> = results
                .iter()
                .flatten()
                .map(|row| row.get::<i32, _>(0))
                .collect();
            assert_eq!(values, [Some(7)]);
        }

        #[tokio::test]
        async fn save_transaction_drains_then_sends_the_name_unquoted() {
            let name = "a]b'c\"[d";
            let (mut client, sent) =
                client_with_unread_result(vec![done_select_no_more()], vec![done_no_more()]).await;

            client
                .save_transaction(name)
                .await
                .expect("savepoint should be created");

            let mut expected = TM_SAVE_XACT.to_le_bytes().to_vec();
            expected.extend(b_varbyte_name(name));
            assert_eq!(transaction_manager_requests(&sent), [expected]);
            assert!(!client.is_connection_dead());
        }

        #[tokio::test]
        async fn partial_rollback_keeps_a_transaction_begun_in_drained_results() {
            let name = "before_b";
            let (mut client, sent) = client_with_unread_result(
                vec![env_change_begin_transaction(7), done_select_no_more()],
                vec![done_no_more()],
            )
            .await;
            assert!(!client.inner.has_active_transaction());

            client
                .rollback_to_savepoint(name)
                .await
                .expect("partial rollback should succeed");

            let mut expected = TM_ROLLBACK_XACT.to_le_bytes().to_vec();
            expected.extend(b_varbyte_name(name));
            expected.push(0); // XACT_FLAGS: no new transaction.
            assert_eq!(transaction_manager_requests(&sent), [expected]);
            assert!(client.inner.has_active_transaction());
            assert!(!client.is_connection_dead());
        }

        #[tokio::test]
        async fn rollback_that_ends_the_transaction_is_reported() {
            let (mut client, sent) = client_with_unread_result(
                vec![env_change_begin_transaction(7), done_select_no_more()],
                vec![env_change_rollback_transaction(), done_no_more()],
            )
            .await;

            let result = client.rollback_to_savepoint("outer").await;

            assert!(
                matches!(&result, Err(Error::Tds(TdsError::UsageError(message)))
                    if message.contains("rolled back the entire transaction")),
                "{result:?}"
            );
            let mut expected = TM_ROLLBACK_XACT.to_le_bytes().to_vec();
            expected.extend(b_varbyte_name("outer"));
            expected.push(0); // XACT_FLAGS: no new transaction.
            assert_eq!(transaction_manager_requests(&sent), [expected]);
            assert!(!client.inner.has_active_transaction());
            assert!(!client.is_connection_dead());
        }

        #[tokio::test]
        async fn a_usage_error_from_the_drain_sends_no_rollback() {
            let (mut client, sent) = client_with_unread_result(
                vec![
                    env_change_begin_transaction(7),
                    done_more(),
                    order(),
                    done_no_more(),
                ],
                vec![env_change_rollback_transaction(), done_no_more()],
            )
            .await;

            let result = client.rollback_to_savepoint("outer").await;

            assert!(
                matches!(&result, Err(Error::Tds(TdsError::UsageError(message)))
                    if message.starts_with("Unexpected token")),
                "{result:?}"
            );
            assert!(transaction_manager_requests(&sent).is_empty());
            assert!(client.inner.has_active_transaction());
            assert!(client.is_connection_dead());
        }

        #[tokio::test]
        async fn rollback_outside_a_transaction_returns_the_server_error() {
            let (mut client, _) = client_with_unread_result(
                vec![done_select_no_more()],
                vec![
                    sql_error(3903, 16, "no corresponding BEGIN TRANSACTION"),
                    done_no_more(),
                ],
            )
            .await;

            let result = client.rollback_to_savepoint("sp").await;

            assert!(
                matches!(&result, Err(Error::Tds(TdsError::SqlServerError { diagnostics }))
                    if diagnostics.errors.first().map(|e| e.number) == Some(3903)),
                "{result:?}"
            );
            assert!(!client.is_connection_dead());
        }

        #[tokio::test]
        async fn unknown_savepoint_error_keeps_the_transaction_active() {
            let (mut client, _) = client_with_unread_result(
                vec![env_change_begin_transaction(7), done_select_no_more()],
                vec![sql_error(6401, 16, "Cannot roll back nope"), done_no_more()],
            )
            .await;

            let result = client.rollback_to_savepoint("nope").await;

            assert!(
                matches!(&result, Err(Error::Tds(TdsError::SqlServerError { diagnostics }))
                    if diagnostics.errors.first().map(|e| e.number) == Some(6401)),
                "{result:?}"
            );
            assert!(client.inner.has_active_transaction());
            assert!(!client.is_connection_dead());
        }

        #[tokio::test]
        async fn drain_errors_are_returned_without_sending_the_request() {
            for rollback in [false, true] {
                let (mut client, sent) = client_with_unread_result(
                    vec![sql_error(50001, 16, "unread error"), done_select_no_more()],
                    Vec::new(),
                )
                .await;

                let result = if rollback {
                    client.rollback_to_savepoint("sp").await
                } else {
                    client.save_transaction("sp").await
                };

                assert!(
                    matches!(&result, Err(Error::Tds(TdsError::SqlServerError { diagnostics }))
                        if diagnostics.errors.first().map(|e| e.number) == Some(50001)),
                    "{result:?}"
                );
                assert!(transaction_manager_requests(&sent).is_empty());
                assert!(!client.is_connection_dead());
            }
        }

        #[tokio::test]
        async fn known_dead_connections_are_rejected() {
            let (inner, sent) = tds_client_from_tokens_capturing(Vec::new());
            let mut client = client_for_test(inner);
            client.inner.mark_connection_dead();

            for result in [
                client.save_transaction("sp").await,
                client.rollback_to_savepoint("sp").await,
            ] {
                assert!(
                    matches!(result, Err(Error::Tds(TdsError::ConnectionClosed(_)))),
                    "{result:?}"
                );
            }
            assert!(sent.lock().expect("capture lock").is_empty());
        }

        #[tokio::test]
        async fn dropping_while_awaiting_the_response_retires_the_connection() {
            use futures_util::poll;

            for rollback in [false, true] {
                let gate = Arc::new(tokio::sync::Semaphore::new(0));
                let mut client = client_for_test(tds_client_from_tokens_gated(
                    vec![done_no_more()],
                    gate,
                    Arc::default(),
                ));
                {
                    let mut request: std::pin::Pin<Box<dyn Future<Output = Result<()>>>> =
                        if rollback {
                            Box::pin(client.rollback_to_savepoint("sp"))
                        } else {
                            Box::pin(client.save_transaction("sp"))
                        };
                    assert!(poll!(request.as_mut()).is_pending());
                }
                assert!(client.is_connection_dead(), "rollback: {rollback}");
                assert!(matches!(
                    client.save_transaction("sp").await,
                    Err(Error::Tds(TdsError::ConnectionClosed(_)))
                ));
            }
        }

        async fn assert_drop_mid_write_retires(
            request: impl AsyncFn(&mut Client) -> Result<()>,
            expected: &[u8],
        ) {
            use futures_util::poll;

            // Only the setup batch can finish writing. The drain and transaction
            // responses are ready, so the next pending I/O must be the write.
            let (inner, sent) = tds_client_from_tokens_write_gated(
                vec![
                    col_metadata(int_columns(1)),
                    done_select_no_more(),
                    done_no_more(),
                ],
                Arc::new(tokio::sync::Semaphore::new(1)),
            );
            let mut client = client_for_test(inner);
            {
                let mut batch = Box::pin(client.inner.execute("SELECT 1".into(), ()));
                let result = poll!(batch.as_mut());
                assert!(
                    matches!(result, Poll::Ready(Ok(StatementResult::Rows))),
                    "{result:?}"
                );
            }
            assert!(!client.is_connection_dead());

            let mut writing = Box::pin(request(&mut client));
            let result = poll!(writing.as_mut());
            assert!(
                result.is_pending(),
                "transaction write did not pause: {result:?}"
            );
            assert_eq!(transaction_manager_requests(&sent), [expected]);
            drop(writing);

            assert!(
                client.is_connection_dead(),
                "dropping the pending transaction write did not retire the connection"
            );
            let mut retry = Box::pin(request(&mut client));
            let result = poll!(retry.as_mut());
            assert!(
                matches!(
                    result,
                    Poll::Ready(Err(Error::Tds(TdsError::ConnectionClosed(_))))
                ),
                "{result:?}"
            );
            assert_eq!(transaction_manager_requests(&sent), [expected]);
        }

        // Request payloads after ALL_HEADERS (MS-TDS 2.2.6.9).
        #[tokio::test]
        async fn dropping_begin_transaction_mid_write_retires_the_connection() {
            assert_drop_mid_write_retires(
                async |client| client.begin_transaction().await,
                &[5, 0, 0, 0],
            )
            .await;
        }

        #[tokio::test]
        async fn dropping_commit_transaction_mid_write_retires_the_connection() {
            assert_drop_mid_write_retires(
                async |client| client.commit_transaction().await,
                &[7, 0, 0, 0],
            )
            .await;
        }

        #[tokio::test]
        async fn dropping_rollback_transaction_mid_write_retires_the_connection() {
            assert_drop_mid_write_retires(
                async |client| client.rollback_transaction().await,
                &[8, 0, 0, 0],
            )
            .await;
        }

        #[tokio::test]
        async fn dropping_save_transaction_mid_write_retires_the_connection() {
            assert_drop_mid_write_retires(
                async |client| client.save_transaction("sp").await,
                &[9, 0, 4, b's', 0, b'p', 0],
            )
            .await;
        }
    }

    #[tokio::test]
    async fn ping_uses_cached_status_without_a_server_response() {
        // An empty replay transport fails any request that tries to read a response.
        let mut client = client_for_test(tds_client_from_tokens(Vec::new()));
        client
            .ping()
            .await
            .expect("cached ping should not require a server response");
        assert!(!client.is_connection_dead());

        client.inner.mark_connection_dead();
        assert!(matches!(
            client.ping().await,
            Err(Error::Tds(mssql_tds::error::Error::ConnectionClosed(_)))
        ));
    }

    #[tokio::test]
    async fn ping_rejects_a_closed_connection() {
        let mut client = client_for_test(tds_client_from_tokens(Vec::new()));
        client
            .inner
            .close_connection()
            .await
            .expect("scripted connection should close successfully");
        assert!(matches!(
            client.ping().await,
            Err(Error::Tds(mssql_tds::error::Error::ConnectionClosed(_)))
        ));
    }

    #[tokio::test]
    async fn ping_preserves_outstanding_results() {
        let mut client = client_for_test(tds_client_from_int_rows(vec![vec![7], vec![8]]));
        client
            .inner
            .execute("SELECT application_rows".into(), ())
            .await
            .expect("scripted query should start successfully");
        let session = Arc::clone(&client.prepared_session);

        client
            .ping()
            .await
            .expect("cached ping should preserve an outstanding query");

        assert!(Arc::ptr_eq(&session, &client.prepared_session));
        let results = Client::collect_results(&mut client.inner)
            .await
            .expect("outstanding results should remain readable after ping")
            .into_results();
        assert_eq!(results.len(), 1);
        let rows = results.first().expect("expected the scripted result set");
        let values: Vec<_> = rows.iter().map(|row| row.get::<i32, _>(0)).collect();
        assert_eq!(values, [Some(7), Some(8)]);
    }

    #[tokio::test]
    async fn ping_recycling_uses_cached_status() {
        use deadpool::managed::{Manager, Metrics};

        let manager = crate::TdsManager::new(Config::new())
            .with_recycling_method(crate::RecyclingMethod::Ping);
        let mut client = client_for_test(tds_client_from_tokens(Vec::new()));
        manager
            .recycle(&mut client, &Metrics::default())
            .await
            .expect("Ping recycling should not require a server response");

        client.inner.mark_connection_dead();
        assert!(
            manager
                .recycle(&mut client, &Metrics::default())
                .await
                .is_err()
        );
    }

    #[test]
    fn config_to_datasource() {
        let mut cfg = Config::new();
        cfg.host("myserver").port(1433).database("testdb");
        assert_eq!(cfg.datasource_string(), "tcp:myserver,1433");
    }

    #[test]
    fn client_is_send_for_pooling() {
        fn assert_send<T: Send>() {}
        assert_send::<Client>();
    }
}
