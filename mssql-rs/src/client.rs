// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
// Portions derived from saurabh500/mssql-tiberius-bridge (MIT).

//! SQL Server client with tiberius-compatible query methods.
//!
//! The [`Client`] wraps `mssql-tds`'s `TdsClient` and provides the familiar
//! tiberius API: [`simple_query`](Client::simple_query),
//! [`query`](Client::query) with positional parameters, and
//! [`execute`](Client::execute) for DML.

use mssql_tds::connection::tds_client::{ResultSet, StatementResult, TdsClient, TdsRequest};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::message::transaction_management::TransactionIsolationLevel;
use std::marker::PhantomData;
use std::sync::Arc;

use futures_core::Stream;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::operation::{Operation, ensure_usable};
use crate::query::{ExecuteResult, QueryResult, ToSql, build_params_with_string_encoding};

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
/// This applies to queries, execution, prepared statements, and bulk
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

    /// Return whether MARS (`[MC-SMP]`) is enabled on this connection.
    pub fn is_mars_enabled(&self) -> bool {
        self.inner.is_mars_enabled()
    }

    /// Create a concurrent MARS [`Request`] handle borrowing `&self`.
    ///
    /// Multiple [`Request`] handles can execute queries and stream rows
    /// concurrently on the same MARS-enabled [`Client`]. Each handle is
    /// lifetime-bound to `&self` so it cannot outlive the client or a pool
    /// checkout.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] if MARS is not enabled on this connection or if
    /// the connection is closed/dead.
    pub fn request(&self) -> Result<Request<'_>> {
        self.ensure_usable()?;
        let inner = self.inner.create_request().map_err(Error::Tds)?;
        Ok(Request {
            state: RequestState {
                inner,
                interrupted: false,
            },
            send_string_parameters_as_unicode: self.send_string_parameters_as_unicode,
            _client: PhantomData,
        })
    }

    /// Begin a shared connection-scoped transaction on a MARS connection via `&self`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] if MARS is not enabled or the transaction request fails.
    pub async fn begin_transaction_shared(
        &self,
        isolation_level: TransactionIsolationLevel,
    ) -> Result<()> {
        self.ensure_usable()?;
        Box::pin(
            self.inner
                .begin_transaction_shared(isolation_level, None, ()),
        )
        .await
        .map_err(Error::Tds)
    }

    /// Commit the shared connection-scoped transaction on a MARS connection via `&self`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] if MARS is not enabled or the commit fails.
    pub async fn commit_transaction_shared(&self) -> Result<()> {
        self.ensure_usable()?;
        Box::pin(self.inner.commit_transaction_shared(None, ()))
            .await
            .map_err(Error::Tds)
    }

    /// Roll back the shared connection-scoped transaction on a MARS connection via `&self`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] if MARS is not enabled or the rollback fails.
    pub async fn rollback_transaction_shared(&self) -> Result<()> {
        self.ensure_usable()?;
        Box::pin(self.inner.rollback_transaction_shared(None, ()))
            .await
            .map_err(Error::Tds)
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
    /// On a MARS connection the reset first waits for the sessions of dropped
    /// [`Request`]s to settle; each settles within the driver's own bound.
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
        if reset.inner.is_mars_enabled() {
            reset.inner.wait_for_mars_idle(None, None).await?;
            reset.inner.try_prepare_reset_connection(false)?;
        } else {
            reset.inner.prepare_reset_connection(false);
        }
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
    ///
    /// For MARS connections, this also waits for the sessions of dropped
    /// [`Request`]s to settle, verifies no active requests or cleanup tasks
    /// remain, and revokes any idle stale handles before pool reuse.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] containing
    /// [`ConnectionClosed`](mssql_tds::error::Error::ConnectionClosed) if the
    /// driver has marked the connection dead, or [`UsageError`](mssql_tds::error::Error::UsageError)
    /// if a MARS connection still has active requests, including an unfinished
    /// stream on this client.
    pub async fn ping(&mut self) -> Result<()> {
        self.ensure_usable()?;
        self.inner.wait_for_mars_idle(None, None).await?;
        self.inner.try_revoke_if_idle().map_err(Error::Tds)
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

/// A concurrent MARS request handle bound to a [`Client`] by lifetime `'a`.
///
/// Created by [`Client::request`]. Multiple `Request<'a>` handles can execute
/// queries and stream rows concurrently over the same underlying MARS-enabled
/// physical connection.
///
/// # Cancellation safety
///
/// Dropping an operation of this request while its I/O is pending leaves the
/// request's session mid-response, so later operations on the same `Request`
/// fail without I/O; drop it and create a new one. Dropping the `Request` hands
/// its unfinished session to the driver's cleanup. When the cleanup settles the
/// session, the [`Client`] and sibling requests stay usable. If the unfinished
/// request ran inside or changed the shared transaction, carried a dispatched
/// unacknowledged reset, or is already unsettleable (for example an `ATTENTION`
/// already outstanding), it retires the physical connection immediately even if
/// transport cleanup could otherwise succeed. Failed or timed-out cleanup (an
/// `ATTENTION` the server does not acknowledge within its bound, or a failed
/// read or write) also retires the physical connection: the [`Client`] and
/// every sibling request then report it dead through
/// [`is_connection_dead`](Self::is_connection_dead) and must be discarded. As
/// on [`Client`], streams may be dropped between yielded rows and drained by
/// [`close`](Self::close) or the next operation on the same `Request`, but
/// dropping the `Request` itself with unread rows inside a transaction retires
/// the connection immediately.
///
/// # Recovery
///
/// A connection that broke while idle is recovered by the next statement that
/// needs it, when [`Config::connect_retry_count`](crate::Config::connect_retry_count)
/// allows. The driver then revokes every request created before the recovery
/// except the one whose statement recovered it: a statement on a revoked
/// request fails with [`UsageError`](mssql_tds::error::Error::UsageError)
/// before anything is sent, while the connection itself is healthy. This
/// binding does not replace such a request; drop it and create a new one with
/// [`Client::request`].
pub struct Request<'a> {
    state: RequestState,
    send_string_parameters_as_unicode: bool,
    _client: PhantomData<&'a Client>,
}

/// Health of one [`Request`]: an interrupted operation poisons the request;
/// settling its session on drop decides whether the shared connection survives.
struct RequestState {
    inner: TdsRequest,
    interrupted: bool,
}

impl crate::operation::ConnectionHealth for RequestState {
    fn is_dead(&self) -> bool {
        self.interrupted || self.inner.is_connection_dead()
    }

    fn mark_dead(&mut self) {
        self.interrupted = true;
    }
}

impl RequestState {
    fn operation(&mut self) -> Result<Operation<'_, Self>> {
        if self.interrupted {
            return Err(Error::Tds(mssql_tds::error::Error::UsageError(
                "an earlier operation on this MARS request was interrupted mid-I/O; \
                 drop the request and create a new one"
                    .into(),
            )));
        }
        Operation::new(self)
    }
}

impl Request<'_> {
    /// Execute a raw SQL batch without parameters and collect all result sets.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] on SQL errors or connection issues.
    pub async fn simple_query(&mut self, sql: impl Into<String>) -> Result<QueryResult> {
        let sql = sql.into();
        let mut operation = self.state.operation()?;
        let result = async {
            Box::pin(operation.inner.close_query())
                .await
                .map_err(Error::Tds)?;
            let _ = Box::pin(operation.inner.execute(sql, ()))
                .await
                .map_err(Error::Tds)?;
            Self::collect_request_results(&mut operation.inner).await
        }
        .await;
        operation.complete(result)
    }

    /// Execute a parameterized query with positional `@P1, @P2, ...` parameters.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Conversion`] for invalid parameters and [`Error::Tds`]
    /// on SQL or connection errors.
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
        let mut operation = self.state.operation()?;
        let result = async {
            Box::pin(operation.inner.close_query())
                .await
                .map_err(Error::Tds)?;
            let _ = Box::pin(operation.inner.execute_sp_executesql(sql, rpc_params, ()))
                .await
                .map_err(Error::Tds)?;
            Self::collect_request_results(&mut operation.inner).await
        }
        .await;
        operation.complete(result)
    }

    /// Execute a DML statement and return affected row counts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Conversion`] for invalid parameters and [`Error::Tds`]
    /// on SQL or connection errors.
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
        let mut operation = self.state.operation()?;
        let result = async {
            let inner = &mut operation.inner;
            Box::pin(inner.close_query()).await.map_err(Error::Tds)?;
            let mut result = match rpc_params {
                None => Box::pin(inner.execute(sql, ())).await.map_err(Error::Tds)?,
                Some(p) => Box::pin(inner.execute_sp_executesql(sql, p, ()))
                    .await
                    .map_err(Error::Tds)?,
            };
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
                result = Box::pin(inner.advance()).await.map_err(Error::Tds)?;
            }
            Ok(ExecuteResult { counts })
        }
        .await;
        operation.complete(result)
    }

    /// Execute a parameterized query and stream rows incrementally from the wire.
    pub fn query_streamed<'b>(
        &'b mut self,
        sql: impl Into<String>,
        params: &[&dyn ToSql],
    ) -> std::pin::Pin<Box<dyn Stream<Item = Result<crate::row::Row>> + Send + 'b>> {
        let sql = sql.into();
        let rpc_params = if params.is_empty() {
            Ok(None)
        } else {
            build_params_with_string_encoding(params, self.send_string_parameters_as_unicode)
                .map(Some)
        };
        let state = &mut self.state;
        Box::pin(async_stream::try_stream! {
            let rpc_params = rpc_params?;
            let mut operation = state.operation()?;
            let result: Result<()> = async {
                Box::pin(operation.inner.close_query()).await.map_err(Error::Tds)?;
                let _ = match rpc_params {
                    None => Box::pin(operation.inner.execute(sql, ())).await.map_err(Error::Tds)?,
                    Some(p) => Box::pin(operation.inner.execute_sp_executesql(sql, p, ()))
                        .await
                        .map_err(Error::Tds)?,
                };
                Ok(())
            }.await;
            operation.complete(result)?;

            let mut result_index = 0;
            while state.inner.on_rows() || Self::advance_to_rows(state).await? {
                let schema = crate::row::RowSchema::from_metadata(state.inner.get_metadata());
                let mut writer =
                    crate::row::DriverRowWriter::with_result_index(schema, result_index);
                while {
                    let mut operation = state.operation()?;
                    let result = operation.inner.next_row_into(&mut writer)
                        .await
                        .map_err(Error::Tds);
                    operation.complete(result)?
                } {
                    yield writer.take_row();
                }
                result_index += 1;
                if !Self::advance_to_rows(state).await? {
                    break;
                }
            }
            let mut operation = state.operation()?;
            let result = Box::pin(operation.inner.close_query()).await.map_err(Error::Tds);
            operation.complete(result)?;
        })
    }

    /// Raw-batch streaming counterpart of [`query_streamed`](Self::query_streamed).
    pub fn simple_query_streamed<'b>(
        &'b mut self,
        sql: impl Into<String>,
    ) -> std::pin::Pin<Box<dyn Stream<Item = Result<crate::row::Row>> + Send + 'b>> {
        self.query_streamed(sql, &[])
    }

    /// Drain any remaining unread results and return this request's SMP session
    /// to the connection's session cache.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Tds`] if draining unread results fails.
    pub async fn close(&mut self) -> Result<()> {
        let mut operation = self.state.operation()?;
        let result = Box::pin(operation.inner.close_query())
            .await
            .map_err(Error::Tds);
        operation.complete(result)
    }

    /// Returns `true` if the shared MARS connection currently has an active transaction.
    pub fn has_active_transaction(&self) -> bool {
        self.state.inner.has_active_transaction()
    }

    /// Returns `true` if the underlying physical MARS connection is known dead.
    ///
    /// A request revoked by a sibling's recovery is not dead: this returns
    /// `false` while its statements fail (see [`Request`]'s recovery notes).
    pub fn is_connection_dead(&self) -> bool {
        self.state.inner.is_connection_dead()
    }

    async fn advance_to_rows(state: &mut RequestState) -> Result<bool> {
        let mut operation = state.operation()?;
        let result = Box::pin(operation.inner.advance_to_rows())
            .await
            .map_err(Error::Tds);
        operation.complete(result)
    }

    async fn collect_request_results(inner: &mut TdsRequest) -> Result<QueryResult> {
        let mut result_sets: Vec<Vec<crate::row::Row>> = Vec::new();
        let mut result_index = 0;

        while inner.on_rows()
            || Box::pin(inner.advance_to_rows())
                .await
                .map_err(Error::Tds)?
        {
            let schema = crate::row::RowSchema::from_metadata(inner.get_metadata());
            let mut writer = crate::row::DriverRowWriter::with_result_index(schema, result_index);
            let mut rows: Vec<crate::row::Row> = Vec::new();

            while inner.next_row_into(&mut writer).await.map_err(Error::Tds)? {
                rows.push(writer.take_row());
            }

            result_sets.push(rows);
            result_index += 1;

            if !Box::pin(inner.advance_to_rows())
                .await
                .map_err(Error::Tds)?
            {
                break;
            }
        }
        Box::pin(inner.close_query()).await.map_err(Error::Tds)?;
        Ok(QueryResult { result_sets })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mssql_tds::test_client_support::{tds_client_from_int_rows, tds_client_from_tokens};

    fn client_for_test(inner: TdsClient) -> Client {
        Client {
            inner,
            send_string_parameters_as_unicode: true,
            prepared_session: Arc::new(()),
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
