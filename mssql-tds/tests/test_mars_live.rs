// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Live SQL Server MARS (`[MC-SMP]`) integration tests (Slices 3–5).
//!
//! Uses the shared SQL-auth TCP fixture on every platform. An explicit
//! `MARS_LIVE_DATASOURCE` selects an integrated-auth endpoint instead. Tests
//! record what the environment decided (`EMPIRICAL ...` on stderr), which
//! nextest keeps for a passing test only with `--success-output immediate` or
//! `--no-capture`.

#[cfg(test)]
mod common;

#[cfg(test)]
mod mars_live_tests {
    use std::panic::AssertUnwindSafe;

    use futures::FutureExt;

    use crate::common::{build_tcp_datasource, create_context, init_tracing};
    use mssql_tds::connection::bulk_copy::{BulkCopy, BulkLoadRow};
    use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
    use mssql_tds::connection::tds_client::{
        ExecuteOptions, PreparedStatement, ResultSet, StatementResult, StreamedParamStatus,
        TdsClient,
    };
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{CancelHandle, EncryptionOptions, EncryptionSetting};
    use mssql_tds::datatypes::column_values::ColumnValues;
    use mssql_tds::datatypes::sqltypes::SqlType;
    use mssql_tds::error::Error;
    use mssql_tds::message::parameters::rpc_parameters::{
        RpcParameter, StatusFlags, StreamedSqlType,
    };
    use mssql_tds::message::transaction_management::TransactionIsolationLevel;
    use mssql_tds::token::tokens::SqlCollation;

    #[ctor::ctor]
    fn init() {
        init_tracing();
    }

    /// 10,000 rows for results that outrun the receive window, read from no
    /// catalog: a result stalled mid-scan of `sys.all_objects` holds a key lock
    /// on the catalog, and a parallel test's temp-table cleanup (`droptemp` on
    /// `tempdb.sys.sysschobjs`) deadlocked with it (Msg 1205).
    macro_rules! stall_rows {
        () => {
            "(VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) d0(n) \
             CROSS JOIN (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) d1(n) \
             CROSS JOIN (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) d2(n) \
             CROSS JOIN (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) d3(n)"
        };
    }

    async fn connect_mars(
        encryption_mode: EncryptionSetting,
    ) -> mssql_tds::core::TdsResult<TdsClient> {
        connect_mars_with(encryption_mode, |_| {}).await
    }

    async fn connect_mars_with(
        encryption_mode: EncryptionSetting,
        configure: impl FnOnce(&mut ClientContext),
    ) -> mssql_tds::core::TdsResult<TdsClient> {
        let provider = TdsConnectionProvider {};
        let (ctx, datasource) = if let Ok(ds) = std::env::var("MARS_LIVE_DATASOURCE") {
            let mut ctx = ClientContext::default();
            ctx.database = "master".to_string();
            ctx.tds_authentication_method = TdsAuthenticationMethod::SSPI;
            ctx.encryption_options = EncryptionOptions {
                mode: encryption_mode,
                trust_server_certificate: true,
                host_name_in_cert: None,
                server_certificate: None,
            };
            ctx.mars_enabled = true;
            configure(&mut ctx);
            (ctx, ds)
        } else {
            let mut ctx = create_context();
            ctx.mars_enabled = true;
            ctx.encryption_options.mode = encryption_mode;
            configure(&mut ctx);
            (ctx, build_tcp_datasource())
        };
        let requested = ctx.encryption_options.mode;
        let client = provider.create_client(ctx, &datasource, None).await?;
        assert!(
            requested == EncryptionSetting::PreferOff
                || connects_localdb()
                || client.is_encrypted(),
            "{requested:?} connected without TLS"
        );
        Ok(client)
    }

    /// `TdsConnectionProvider` connects LocalDB with `PreferOff`, whatever the
    /// context asks.
    fn connects_localdb() -> bool {
        std::env::var("MARS_LIVE_DATASOURCE").is_ok_and(|ds| {
            let ds = ds.trim().to_lowercase();
            ds.starts_with("(localdb)\\") || ds.starts_with("(localdb)/")
        })
    }

    /// Records the transport a pass ran. The server decides it for `PreferOff`:
    /// the Linux and ARM CI legs force TLS.
    fn record_transport(requested: EncryptionSetting, client: &TdsClient) {
        let transport = if client.is_encrypted() {
            "TLS"
        } else {
            "plaintext"
        };
        let localdb = if connects_localdb() {
            " (LocalDB, connected with PreferOff)"
        } else {
            ""
        };
        eprintln!("EMPIRICAL transport: requested {requested:?}, ran {transport}{localdb}");
    }

    fn expect_int(row: &[ColumnValues]) -> i32 {
        match row.first() {
            Some(ColumnValues::Int(v)) => *v,
            other => panic!("expected Int, got {other:?}"),
        }
    }

    fn expect_str(row: &[ColumnValues], idx: usize) -> String {
        match row.get(idx) {
            Some(ColumnValues::String(s)) => s.to_utf8_string(),
            other => panic!("expected String at col {idx}, got {other:?}"),
        }
    }

    fn alternate_collation(master: &str) -> &'static str {
        if master.eq_ignore_ascii_case("Japanese_CI_AS") {
            "SQL_Latin1_General_CP1_CI_AS"
        } else {
            "Japanese_CI_AS"
        }
    }

    #[test]
    fn alternate_collation_differs_from_master() {
        assert_eq!(
            alternate_collation("Japanese_CI_AS"),
            "SQL_Latin1_General_CP1_CI_AS"
        );
        assert_eq!(
            alternate_collation("japanese_ci_as"),
            "SQL_Latin1_General_CP1_CI_AS"
        );
        assert_eq!(
            alternate_collation("SQL_Latin1_General_CP1_CI_AS"),
            "Japanese_CI_AS"
        );
    }

    #[tokio::test]
    async fn live_mars_concurrent_interleaved_selects_and_large_window()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        assert!(client.is_mars_enabled());

        let mut r1 = client.create_request()?;
        let mut r2 = client.create_request()?;

        // Each result, about 1 MB, is more than the 64 packets a session's window
        // starts with on SQL Server 2017+ (and the 4 of other servers), so the
        // server sends it only as the client's window updates arrive.
        let sql1 = concat!(
            "SELECT TOP (1000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n, REPLICATE(N'A', 500) AS pad FROM ",
            stall_rows!()
        );
        let sql2 = concat!(
            "SELECT TOP (1000) CAST(1000 + ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT) AS n, REPLICATE(N'B', 500) AS pad FROM ",
            stall_rows!()
        );
        let growths_before = client.mars_window_growths().expect("MARS");

        assert_eq!(
            r1.execute(sql1.to_string(), ()).await?,
            StatementResult::Rows
        );
        assert_eq!(
            r2.execute(sql2.to_string(), ()).await?,
            StatementResult::Rows
        );

        let read = async {
            for i in 1..=1000 {
                let row1 = r1.next_row().await?.expect("row1");
                let row2 = r2.next_row().await?.expect("row2");
                assert_eq!(
                    match &row1[0] {
                        ColumnValues::BigInt(v) => *v,
                        other => panic!("unexpected {other:?}"),
                    },
                    i
                );
                assert_eq!(expect_int(&row2), 1000 + i as i32);
                assert_eq!(expect_str(&row1, 1).len(), 500);
                assert_eq!(expect_str(&row2, 1).len(), 500);
            }
            assert!(r1.next_row().await?.is_none());
            assert!(r2.next_row().await?.is_none());
            Ok::<_, Error>(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(60), read)
            .await
            .expect("the window opens as the client reads")?;
        let grew = client.mars_window_growths().expect("MARS") - growths_before;
        r1.close_query().await?;
        r2.close_query().await?;
        // A 1 MB result grows its session's window at most once. The cache keeps
        // one grown session with its growth and closes a second, which holds no
        // more, so both sessions stay cached unless both grew.
        assert!(grew <= 2, "{grew} growth steps");
        let cached = client.mars_cached_session_count();
        eprintln!(
            "EMPIRICAL window growth: interleaved selects grew {grew} steps, {cached} sessions cached"
        );
        assert_eq!(cached, if grew == 2 { 1 } else { 2 }, "{grew} growth steps");

        client.close_connection().await?;
        Ok(())
    }

    #[tokio::test]
    async fn live_mars_shared_transaction_visibility_and_error_3981()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        client
            .execute(
                "CREATE TABLE #mars_txn_test (id INT PRIMARY KEY)".to_string(),
                (),
            )
            .await?;
        client.close_query().await?;

        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await?;
        assert!(client.has_active_transaction());

        // The inserting batch stalls mid-result afterwards, keeping its session,
        // so the sibling reads on a session of its own.
        let mut r_ins = client.create_request()?;
        let inserted = r_ins
            .execute(
                concat!(
                    "INSERT INTO #mars_txn_test VALUES (42); \
                     SELECT TOP (5000) REPLICATE(N'I', 400) AS pad FROM ",
                    stall_rows!()
                )
                .to_string(),
                (),
            )
            .await?;
        if !matches!(inserted, StatementResult::Rows) {
            assert!(r_ins.advance_to_rows().await?);
        }

        let mut r_sel = client.create_request()?;
        r_sel
            .execute("SELECT id FROM #mars_txn_test".to_string(), ())
            .await?;
        assert_eq!(client.active_mars_request_count(), 2);
        let row = r_sel.next_row().await?.unwrap();
        assert_eq!(expect_int(&row), 42);
        r_sel.close_query().await?;
        r_ins.close_query().await?;

        // Open a multi-packet result inside the explicit transaction that outruns any
        // receive window, so it stays pending: 10 MB, more than the 8 MiB a session
        // reused from the cache keeps after r_ins's read grew it. Then attempt COMMIT:
        // SQL Server rejects COMMIT with error 3981 when another MARS request is still
        // pending.
        let mut r_open = client.create_request()?;
        r_open
            .execute(
                concat!(
                    "SELECT TOP (5000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n, REPLICATE(N'X', 1000) AS pad FROM ",
                    stall_rows!()
                )
                .to_string(),
                (),
            )
            .await?;
        assert!(r_open.next_row().await?.is_some());

        let commit_while_open = client.commit_transaction_shared(None, ()).await;
        let active_right_after_3981 = client.has_active_transaction();
        r_open.abandon_query(10).await?;
        let active_after_abandon = client.has_active_transaction();

        let (mut r_tc, _) = client
            .execute_request("SELECT @@TRANCOUNT".to_string(), ())
            .await?;
        let server_trancount = expect_int(&r_tc.next_row().await?.unwrap());
        r_tc.close_query().await?;
        eprintln!(
            "EMPIRICAL 3981: err={commit_while_open:?}, client_active_after_3981={active_right_after_3981}, \
             client_active_after_abandon={active_after_abandon}, server_trancount={server_trancount}"
        );

        match &commit_while_open {
            Err(Error::SqlServerError { diagnostics }) => {
                assert!(
                    diagnostics.errors.iter().any(|e| e.number == 3981),
                    "expected SQL Server error 3981 when committing with pending MARS request, got: {:?}",
                    diagnostics.errors
                );
                assert_eq!(
                    client.has_active_transaction(),
                    server_trancount > 0,
                    "client transaction tracking must match server @@TRANCOUNT after error 3981"
                );
                if client.has_active_transaction() {
                    client.rollback_transaction_shared(None, ()).await?;
                }
            }
            other => panic!(
                "expected SQL Server error 3981 for COMMIT with pending MARS request, got {other:?}"
            ),
        }

        // Verify clean rollback discards uncommitted insert.
        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await?;
        let (mut r_i2, _) = client
            .execute_request("INSERT INTO #mars_txn_test VALUES (99)".to_string(), ())
            .await?;
        r_i2.close_query().await?;
        client.rollback_transaction_shared(None, ()).await?;
        assert!(!client.has_active_transaction());

        let (mut r_chk, _) = client
            .execute_request(
                "SELECT COUNT(*) FROM #mars_txn_test WHERE id = 99".to_string(),
                (),
            )
            .await?;
        assert_eq!(expect_int(&r_chk.next_row().await?.unwrap()), 0);
        r_chk.close_query().await?;

        client.close_connection().await?;
        Ok(())
    }

    /// A request read to its end can still owe the packet that ends its
    /// response, and the server counts it as pending until that arrives
    /// (spec-ambiguities.md, MS-TDS 2.2.5.3.2): a COMMIT right after the read
    /// waits for it rather than failing with 3981. Responses are sized across
    /// one default packet; how many ended with that packet still owed is
    /// recorded. SQL Server 2025 sent none here, so this only checks that such
    /// COMMITs succeed; the wait for an owed packet is pinned against the mock
    /// (`mock_mars_transaction_requests_wait_for_finished_responses`).
    #[tokio::test]
    async fn live_mars_commit_right_after_reads_ending_near_packet_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await?;
        let mut failures = Vec::new();
        for length in 3800..=4100 {
            let mut request = client.create_request()?;
            request
                .execute(
                    format!("SELECT CAST(REPLICATE('x', {length}) AS VARCHAR(8000))"),
                    (),
                )
                .await?;
            assert!(request.next_row().await?.is_some());
            assert!(request.next_row().await?.is_none());
            if let Err(error) = client.commit_transaction_shared(None, ()).await {
                failures.push((length, error));
            }
            drop(request);
            if !client.has_active_transaction() {
                client
                    .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await?;
            }
        }
        let tails = client
            .mars_unparsed_settlements()
            .map(|counts| counts.tails);
        eprintln!(
            "EMPIRICAL tails: {tails:?}, commits failed: {}",
            failures.len()
        );
        assert!(failures.is_empty(), "{failures:?}");
        client.rollback_transaction_shared(None, ()).await?;

        client.close_connection().await?;
        Ok(())
    }

    /// Records what SQL Server answers a BEGIN sent while a sibling MARS
    /// request's multi-packet result is still pending (expected: error 3988),
    /// and that client transaction tracking matches `@@TRANCOUNT` either way.
    /// The mock models 3988 only once this is measured.
    #[tokio::test]
    async fn live_mars_begin_beside_a_pending_result() -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        let mut r_open = client.create_request()?;
        r_open
            .execute(
                concat!(
                    "SELECT TOP (5000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n, REPLICATE(N'X', 400) AS pad FROM ",
                    stall_rows!()
                )
                .to_string(),
                (),
            )
            .await?;
        assert!(r_open.next_row().await?.is_some());

        let begin = client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await;
        let active_after_begin = client.has_active_transaction();
        r_open.abandon_query(10).await?;

        let (mut r_tc, _) = client
            .execute_request("SELECT @@TRANCOUNT".to_string(), ())
            .await?;
        let server_trancount = expect_int(&r_tc.next_row().await?.unwrap());
        r_tc.close_query().await?;
        eprintln!(
            "EMPIRICAL 3988: begin={begin:?}, client_active_after_begin={active_after_begin}, \
             server_trancount={server_trancount}"
        );

        match &begin {
            Ok(()) => {}
            Err(Error::SqlServerError { diagnostics }) => assert!(
                diagnostics.errors.iter().any(|e| e.number == 3988),
                "expected success or SQL Server error 3988, got: {:?}",
                diagnostics.errors
            ),
            other => panic!("expected success or SQL Server error 3988, got {other:?}"),
        }
        assert_eq!(client.has_active_transaction(), server_trancount > 0);
        if client.has_active_transaction() {
            client.rollback_transaction_shared(None, ()).await?;
        }

        client.close_connection().await?;
        Ok(())
    }

    #[tokio::test]
    async fn live_mars_batch_env_copying_temp_table_error_3997_and_reset_cached_sessions()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;

        let mut r1 = client.create_request()?;
        let mut r2 = client.create_request()?;

        // r1 opens a large multi-packet batch that mutates database context to tempdb
        // and stalls server-side on SMP flow control (the 64-packet base window), so r1
        // is genuinely still mid-batch on SQL Server when r2 starts!
        let first = r1
            .execute(
                concat!(
                    "USE tempdb; SELECT TOP (5000) DB_NAME() AS db, REPLICATE(N'P', 400) AS pad FROM ",
                    stall_rows!()
                )
                .to_string(),
                (),
            )
            .await?;
        if !matches!(first, StatementResult::Rows) {
            assert!(r1.advance_to_rows().await?);
        }
        r2.execute("SELECT DB_NAME() AS db".to_string(), ()).await?;

        let row1 = r1.next_row().await?.unwrap();
        let row2 = r2.next_row().await?.unwrap();
        assert_eq!(expect_str(&row1, 0), "tempdb");
        assert_eq!(expect_str(&row2, 0), "master");
        r2.close_query().await?;
        // Drain r1 to normal batch completion (not cancel) so SQL Server commits r1's
        // batch-local USE tempdb to the connection default environment!
        r1.close_query().await?;

        // After r1 completes, connection default is tempdb (both client-tracked and server-side).
        assert_eq!(client.current_database(), "tempdb");
        let (mut r_after, _) = client
            .execute_request("SELECT DB_NAME()".to_string(), ())
            .await?;
        assert_eq!(expect_str(&r_after.next_row().await?.unwrap(), 0), "tempdb");
        r_after.close_query().await?;

        // #temp table created on r1 is visible to sibling r2 on the same MARS connection.
        // r1's result stays unread, keeping its session, so r2 reads on a session of
        // its own.
        let created = r1
            .execute(
                concat!(
                    "CREATE TABLE #mars_shared_tmp (v INT); INSERT INTO #mars_shared_tmp VALUES (777); \
                     SELECT TOP (5000) REPLICATE(N'T', 400) AS pad FROM ",
                    stall_rows!()
                )
                .to_string(),
                (),
            )
            .await?;
        if !matches!(created, StatementResult::Rows) {
            assert!(r1.advance_to_rows().await?);
        }
        r2.execute("SELECT v FROM #mars_shared_tmp".to_string(), ())
            .await?;
        assert_eq!(client.active_mars_request_count(), 2);
        assert_eq!(expect_int(&r2.next_row().await?.unwrap()), 777);
        r2.close_query().await?;
        r1.close_query().await?;

        // Batch-scoped T-SQL BEGIN TRAN left unclosed in a MARS batch triggers SQL Server error 3997.
        let mut r_tran = client.create_request()?;
        let err = r_tran.execute("BEGIN TRAN; SELECT 1".to_string(), ()).await;
        let tran_err = match err {
            Err(e) => Err(e),
            // close_query reports the errors it drains past, wherever 3997 lands.
            Ok(_) => r_tran.close_query().await,
        };
        match tran_err {
            Err(Error::SqlServerError { diagnostics }) => {
                assert!(
                    diagnostics.errors.iter().any(|e| e.number == 3997),
                    "expected SQL Server error 3997 for unclosed T-SQL batch tran in MARS, got: {:?}",
                    diagnostics.errors
                );
            }
            other => panic!("expected error 3997 for unclosed T-SQL batch tran, got {other:?}"),
        }

        // Restore via RESETCONNECTION and empirically verify pre-cached SMP sessions survive
        // reset! Cache two idle sessions first, whatever the requests above left cached.
        let mut warm1 = client.create_request()?;
        let mut warm2 = client.create_request()?;
        warm1.execute("SELECT 1".to_string(), ()).await?;
        warm2.execute("SELECT 2".to_string(), ()).await?;
        warm1.close_query().await?;
        warm2.close_query().await?;
        let cached = client.mars_cached_session_count();
        assert!(cached >= 2);
        // Each MARS session is a connection of its own to SQL Server, with its own
        // `connection_id`, so reuse is judged on the sessions the server knows.
        const SESSIONS: &str = "SELECT CAST(connection_id AS NVARCHAR(36)) \
             FROM sys.dm_exec_connections WHERE session_id = @@SPID AND net_transport = 'Session'";
        const OWN_SESSION: &str = "SELECT CAST(connection_id AS NVARCHAR(36)) \
             FROM sys.dm_exec_requests WHERE session_id = @@SPID AND request_id = CURRENT_REQUEST_ID()";
        let (mut sessions, _) = client.execute_request(SESSIONS.to_string(), ()).await?;
        let mut before = std::collections::HashSet::new();
        while let Some(row) = sessions.next_row().await? {
            before.insert(expect_str(&row, 0));
        }
        sessions.close_query().await?;
        drop(sessions);
        client.try_prepare_reset_connection(false)?;
        let (mut r3, _) = client
            .execute_request(format!("SELECT DB_NAME(), ({OWN_SESSION})"), ())
            .await?;
        let row3 = r3.next_row().await?.unwrap();
        assert_eq!(expect_str(&row3, 0), "master");
        let mut ran_on = vec![expect_str(&row3, 1)];
        r3.close_query().await?;
        assert!(!client.reset_pending());

        // Exercise TWO concurrent sessions right after RESETCONNECTION to prove pre-cached SMP
        // sessions remain usable on real SQL Server!
        let mut post1 = client.create_request()?;
        let mut post2 = client.create_request()?;
        post1
            .execute(format!("SELECT 111, ({OWN_SESSION})"), ())
            .await?;
        post2
            .execute(format!("SELECT 222, ({OWN_SESSION})"), ())
            .await?;
        let row1 = post1.next_row().await?.unwrap();
        let row2 = post2.next_row().await?.unwrap();
        assert_eq!(expect_int(&row1), 111);
        assert_eq!(expect_int(&row2), 222);
        post1.close_query().await?;
        post2.close_query().await?;
        ran_on.extend([expect_str(&row1, 1), expect_str(&row2, 1)]);
        assert_ne!(ran_on[1], ran_on[2], "two sessions at once");
        assert!(
            ran_on.iter().all(|id| before.contains(id)),
            "the reset kept the cached sessions: {ran_on:?} ran on sessions opened before it, {before:?}"
        );

        client.close_connection().await?;
        Ok(())
    }

    /// Polls `sys.dm_exec_requests` on `monitor`, a connection of its own, every
    /// 10 ms until `done` accepts how many requests SQL Server runs on session
    /// `spid` that match `filter`; fails after 10 s.
    async fn until_server_requests(
        monitor: &mut TdsClient,
        spid: i32,
        filter: &str,
        done: impl Fn(i32) -> bool,
        what: &str,
    ) {
        let count =
            format!("SELECT COUNT(*) FROM sys.dm_exec_requests WHERE session_id = {spid}{filter}");
        let polled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let row = first_row(monitor, &count)
                    .await
                    .expect("the monitor's query");
                if done(expect_int(&row)) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(polled.is_ok(), "the server never showed {what}");
    }

    /// Returns once SQL Server runs a `WAITFOR` on session `spid`. An ATTENTION
    /// that arrives before the server runs the request may be acknowledged only
    /// once the request ends (docs/protocols/spec-ambiguities.md, MS-TDS 2.2.1.7 /
    /// 3.2.5.9), so a test cancels a running request once it sees it run, never
    /// after a fixed time.
    async fn until_waitfor_runs(monitor: &mut TdsClient, spid: i32) {
        until_server_requests(
            monitor,
            spid,
            " AND wait_type = 'WAITFOR'",
            |running| running > 0,
            "the WAITFOR running",
        )
        .await;
    }

    /// Cancels a command cancelled before its rows once the server runs its
    /// `WAITFOR`; one cancelled after its first row needs no wait.
    async fn cancel_once_running(
        monitor: &mut TdsClient,
        spid: i32,
        cancel: &CancelHandle,
        before_rows: bool,
    ) {
        if before_rows {
            until_waitfor_runs(monitor, spid).await;
            cancel.cancel();
        }
    }

    /// The error that ended a cancelled command: its own when it was cancelled
    /// before its rows, else the read's once the first row came and it was
    /// cancelled.
    async fn read_until_cancelled(
        rs: &mut impl ResultSet,
        executed: mssql_tds::core::TdsResult<StatementResult>,
        cancel: &CancelHandle,
    ) -> mssql_tds::core::TdsResult<()> {
        executed?;
        rs.next_row().await?.expect("a first row");
        cancel.cancel();
        while rs.next_row().await?.is_some() {}
        Ok(())
    }

    /// A request carrying a reset that ATTENTION cancels, before its first row
    /// or after it, settles the reset: SQL Server resets the session before it
    /// runs the request (MS-TDS 2.2.3.1.2) and acknowledges that ahead of the
    /// attention's DONE (docs/protocols/spec-ambiguities.md, MS-TDS 2.2.1.7 /
    /// 3.2.5.9), so the connection stays usable and the reset took effect. On a
    /// request, the primary and a leased session.
    #[tokio::test]
    async fn live_mars_cancelled_reset_carrier_settles_its_reset()
    -> Result<(), Box<dyn std::error::Error>> {
        const TEMP_TABLE: &str = "SELECT OBJECT_ID('tempdb..#before_reset')";
        let mut monitor = connect_mars(EncryptionSetting::PreferOff).await?;
        for path in ["request", "primary", "lease"] {
            for before_rows in [true, false] {
                let case = format!("{path}, cancelled before its rows: {before_rows}");
                let mut client = connect_mars(EncryptionSetting::PreferOff).await?;
                record_transport(EncryptionSetting::PreferOff, &client);
                let spid = expect_int(&first_row(&mut client, "SELECT CAST(@@SPID AS int)").await?);
                client
                    .execute("CREATE TABLE #before_reset (v INT)".to_string(), ())
                    .await?;
                client.close_query().await?;
                let row = first_row(&mut client, TEMP_TABLE).await?;
                assert!(
                    matches!(row.first(), Some(ColumnValues::Int(_))),
                    "{case}: {row:?}"
                );
                client.try_prepare_reset_connection(false)?;

                let sql = if before_rows {
                    "WAITFOR DELAY '00:00:30'; SELECT 1".to_string()
                } else {
                    concat!(
                        "SELECT TOP (5000) d0.n, REPLICATE(N'R', 400) AS pad FROM ",
                        stall_rows!()
                    )
                    .to_string()
                };
                let cancel = CancelHandle::new();
                let options = ExecuteOptions {
                    cancel: Some(&cancel),
                    ..Default::default()
                };
                let cancelled = match path {
                    "request" => {
                        let mut request = client.create_request()?;
                        let (executed, ()) = tokio::join!(
                            request.execute(sql, options),
                            cancel_once_running(&mut monitor, spid, &cancel, before_rows)
                        );
                        let cancelled = read_until_cancelled(&mut request, executed, &cancel).await;
                        request.close_query().await?;
                        cancelled
                    }
                    "primary" => {
                        let (executed, ()) = tokio::join!(
                            client.execute(sql, options),
                            cancel_once_running(&mut monitor, spid, &cancel, before_rows)
                        );
                        let cancelled = read_until_cancelled(&mut client, executed, &cancel).await;
                        client.close_query().await?;
                        cancelled
                    }
                    _ => {
                        let handle = client.mars_handle().expect("MARS");
                        let mut lease = handle.acquire_session(false, None, None).await?;
                        let (executed, ()) = tokio::join!(
                            lease.execute(sql, options),
                            cancel_once_running(&mut monitor, spid, &cancel, before_rows)
                        );
                        let cancelled = read_until_cancelled(&mut *lease, executed, &cancel).await;
                        lease.close_query().await?;
                        lease.sync_post_token_state();
                        lease.release();
                        cancelled
                    }
                };
                assert!(
                    matches!(cancelled, Err(Error::OperationCancelledError(_))),
                    "{case}: {cancelled:?}"
                );
                assert!(!client.is_connection_dead(), "{case}");
                assert!(!client.reset_pending(), "{case}");
                let row = first_row(&mut client, TEMP_TABLE).await?;
                assert!(
                    matches!(row.first(), Some(ColumnValues::Null)),
                    "{case}: the reset dropped the temp table, {row:?}"
                );
                client.close_connection().await?;
            }
        }
        monitor.close_connection().await?;
        Ok(())
    }

    /// Two `USE` batches running at once leave the client unable to tell which
    /// one SQL Server applied last, so the next request asks the server.
    #[tokio::test]
    async fn live_mars_overlapping_database_changes_resync_from_the_server()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        let mut r1 = client.create_request()?;
        let mut r2 = client.create_request()?;
        // Each stalls mid-result on SMP flow control, so both are still running
        // on the server when the other's database change is read.
        for (request, database) in [(&mut r1, "tempdb"), (&mut r2, "msdb")] {
            let result = request
                .execute(
                    format!(
                        concat!(
                            "USE {database}; SELECT TOP (5000) DB_NAME() AS db, REPLICATE(N'P', 400) AS pad FROM ",
                            stall_rows!()
                        ),
                        database = database
                    ),
                    (),
                )
                .await?;
            if !matches!(result, StatementResult::Rows) {
                assert!(request.advance_to_rows().await?);
            }
        }
        r1.close_query().await?;
        r2.close_query().await?;
        // The change read last, until a request admitted alone asks.
        assert_eq!(client.current_database(), "msdb");
        assert!(!client.is_environment_known());

        let (mut next, _) = client
            .execute_request("SELECT DB_NAME()".to_string(), ())
            .await?;
        let server_database = expect_str(&next.next_row().await?.unwrap(), 0);
        next.close_query().await?;
        assert!(client.is_environment_known());
        assert_eq!(server_database, "msdb");
        assert_eq!(client.current_database(), server_database);

        drop((r1, r2, next));
        client.close_connection().await?;
        Ok(())
    }

    /// The resync also asks for the database's collation, which non-Unicode
    /// parameters and bulk copy encode with. A request still running when a
    /// sibling switched to a database of another collation copies its own
    /// database back when it ends, and no `ENVCHANGE` reports that collation.
    #[tokio::test]
    async fn live_mars_resync_reports_the_collation_of_the_database_it_finds()
    -> Result<(), Box<dyn std::error::Error>> {
        // Per run: CI legs share one SQL Server, and under a fixed name one leg
        // dropped the database another was using.
        let database = format!("mars_resync_collation_{}", uuid::Uuid::new_v4().simple());
        let database = database.as_str();
        // Stalls mid-result on SMP flow control until it is read.
        const STALLED: &str = concat!(
            "SELECT TOP (5000) REPLICATE(N'P', 400) AS pad FROM ",
            stall_rows!()
        );
        /// The collation a plain connection's `USE` reports in `ENVCHANGE`.
        async fn collation_of(
            client: &mut TdsClient,
            database: &str,
        ) -> mssql_tds::core::TdsResult<SqlCollation> {
            client.execute(format!("USE [{database}]"), ()).await?;
            client.close_query().await?;
            Ok(client.get_collation())
        }

        let mut admin =
            connect_mars_with(EncryptionSetting::On, |ctx| ctx.mars_enabled = false).await?;
        let master_name = expect_str(
            &first_row(
                &mut admin,
                "SELECT CONVERT(nvarchar(128), DATABASEPROPERTYEX('master', 'Collation'))",
            )
            .await?,
            0,
        );
        let target_collation = alternate_collation(&master_name);
        admin
            .execute(
                format!("CREATE DATABASE [{database}] COLLATE {target_collation}"),
                (),
            )
            .await?;
        admin.close_query().await?;

        // Caught, so a failed assertion still drops the database.
        let outcome = AssertUnwindSafe(async {
            let alternate = collation_of(&mut admin, database).await?;
            let master = collation_of(&mut admin, "master").await?;
            assert_ne!(alternate, master);

            for (start, switched_to, collation) in [
                ("master", database, master),
                (database, "master", alternate),
            ] {
                let mut client =
                    connect_mars_with(EncryptionSetting::On, |ctx| ctx.database = start.into())
                        .await?;
                let mut running = client.create_request()?;
                running.execute(STALLED.to_string(), ()).await?;
                let mut switch = client.create_request()?;
                switch.execute(format!("USE [{switched_to}]"), ()).await?;
                switch.close_query().await?;
                assert_eq!(client.current_database(), switched_to);
                assert_ne!(client.get_collation(), collation);
                // Ending last, it copies `start` back.
                running.close_query().await?;

                let (mut next, _) = client.execute_request("SELECT 1".to_string(), ()).await?;
                next.close_query().await?;
                assert_eq!(client.current_database(), start);
                assert_eq!(client.get_collation(), collation);

                drop((running, switch, next));
                client.close_connection().await?;
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        })
        .catch_unwind()
        .await;
        admin
            .execute(
                format!(
                    "USE master; \
                     ALTER DATABASE [{database}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
                     DROP DATABASE [{database}]"
                ),
                (),
            )
            .await?;
        admin.close_query().await?;
        admin.close_connection().await?;
        outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    /// SQL Server copies a MARS request's whole environment back to the
    /// connection when the request ends, changed or not, with no ENVCHANGE for
    /// that overwrite (`docs/protocols/spec-ambiguities.md`, MS-TDS 2.2.7.9). The
    /// request that ends last decides, and once requests overlap the client
    /// cannot see which one that is, so the next request admitted alone asks.
    #[tokio::test]
    async fn live_mars_environment_follows_the_request_that_ends_last()
    -> Result<(), Box<dyn std::error::Error>> {
        // Stalls mid-result on SMP flow control until it is read.
        const STALLED: &str = concat!(
            "SELECT TOP (5000) REPLICATE(N'P', 400) AS pad FROM ",
            stall_rows!()
        );
        async fn environment_after(
            client: &mut TdsClient,
        ) -> Result<(String, String), Box<dyn std::error::Error>> {
            let (mut probe, _) = client
                .execute_request("SELECT DB_NAME(), @@LANGUAGE".to_string(), ())
                .await?;
            let row = probe.next_row().await?.unwrap();
            probe.close_query().await?;
            let server = (expect_str(&row, 0), expect_str(&row, 1));
            assert_eq!(client.current_database(), server.0);
            assert_eq!(client.current_language(), server.1);
            Ok(server)
        }

        // (first, stalled while the second runs to its end; server environment after both)
        let cases = [
            // A batch that changed nothing undoes the USE.
            (
                STALLED.to_string(),
                "USE tempdb; SELECT 1",
                ("master", "us_english"),
            ),
            (
                format!("{STALLED}; SET LANGUAGE Deutsch; SELECT 1"),
                "USE tempdb; SELECT 1",
                ("master", "Deutsch"),
            ),
            (
                format!("{STALLED}; USE tempdb; SELECT 1"),
                "SET LANGUAGE Deutsch; SELECT 1",
                ("tempdb", "us_english"),
            ),
        ];
        for (first_sql, second_sql, expected) in cases {
            let mut client = connect_mars(EncryptionSetting::On).await?;
            let mut first = client.create_request()?;
            let mut second = client.create_request()?;
            first.execute(first_sql, ()).await?;
            second.execute(second_sql.to_string(), ()).await?;
            second.close_query().await?;
            first.close_query().await?;
            let server = environment_after(&mut client).await?;
            assert_eq!((server.0.as_str(), server.1.as_str()), expected);
            drop((first, second));
            client.close_connection().await?;
        }

        // A change only a request admitted after it overlapped: the USE batch
        // ends first, and the second, which changed nothing, ends last.
        let mut client = connect_mars(EncryptionSetting::On).await?;
        let mut first = client.create_request()?;
        let mut second = client.create_request()?;
        first
            .execute(format!("{STALLED}; USE tempdb; SELECT 1"), ())
            .await?;
        second.execute(STALLED.to_string(), ()).await?;
        first.close_query().await?;
        second.close_query().await?;
        assert!(!client.is_environment_known());
        let server = environment_after(&mut client).await?;
        assert_eq!(
            (server.0.as_str(), server.1.as_str()),
            ("master", "us_english")
        );
        drop((first, second));
        client.close_connection().await?;

        // The first USE batch ends on the server before the second starts, but
        // its change is read after the other's.
        let mut monitor = connect_mars(EncryptionSetting::PreferOff).await?;
        let mut client = connect_mars(EncryptionSetting::On).await?;
        let spid = expect_int(&first_row(&mut client, "SELECT CAST(@@SPID AS int)").await?);
        let mut use_tempdb = client.create_request()?;
        let mut use_msdb = client.create_request()?;
        use_tempdb
            .execute("SELECT 1; USE tempdb; SELECT 2".to_string(), ())
            .await?;
        // Its response is small enough to be sent whole, so the batch ends on the
        // server with its change still unread.
        until_server_requests(
            &mut monitor,
            spid,
            "",
            |running| running == 0,
            "the tempdb batch ended",
        )
        .await;
        use_msdb
            .execute("USE msdb; SELECT 1".to_string(), ())
            .await?;
        use_msdb.close_query().await?;
        use_tempdb.close_query().await?;
        let server = environment_after(&mut client).await?;
        assert_eq!(server.0, "msdb", "the tempdb batch ended first");
        drop((use_tempdb, use_msdb));
        client.close_connection().await?;
        monitor.close_connection().await?;
        Ok(())
    }

    /// SQL Server restores the session a recovery login describes. After a reset
    /// of a connection that broke while idle, that is only the initial session
    /// state, so the recovered session is back in the login database; without
    /// the reset it is back in the dead session's database.
    #[tokio::test]
    async fn live_mars_reset_of_a_broken_idle_connection_is_satisfied_by_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        for reset in [false, true] {
            let mut client = connect_mars_with(EncryptionSetting::On, |ctx| {
                ctx.connect_retry_count = 1;
                ctx.connect_retry_interval = 0;
            })
            .await?;
            assert!(client.is_session_recovery_enabled());
            client.execute("USE tempdb".to_string(), ()).await?;
            client.close_query().await?;
            client.abort_mars_transport();
            assert!(client.mars_awaits_recovery());
            if reset {
                client.try_prepare_reset_connection(false)?;
            }

            let (mut probe, _) = client
                .execute_request("SELECT DB_NAME()".to_string(), ())
                .await?;
            let database = expect_str(&probe.next_row().await?.unwrap(), 0);
            probe.close_query().await?;
            assert_eq!(database, if reset { "master" } else { "tempdb" });
            assert_eq!(client.connection_recovery_count(), 1);
            assert!(!client.reset_pending());

            drop(probe);
            client.close_connection().await?;
        }
        Ok(())
    }

    /// A request's output parameters, return status and messages outlive the
    /// session it borrowed: they are still readable once its response has ended
    /// and the session has gone back to the cache.
    #[tokio::test]
    async fn live_mars_request_keeps_its_outputs_after_its_response_ends()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        client
            .execute(
                "CREATE PROCEDURE #mars_outputs @x INT OUTPUT AS \
                 BEGIN PRINT 'from the procedure'; SET @x = 42; RETURN 7; END"
                    .to_string(),
                (),
            )
            .await?;
        client.close_query().await?;

        let mut request = client.create_request()?;
        let output = RpcParameter::new(
            Some("@x".to_string()),
            StatusFlags::BY_REF_VALUE,
            SqlType::Int(None),
        );
        let result = request
            .execute_stored_procedure("#mars_outputs".to_string(), None, Some(vec![output]), ())
            .await?;
        if result != StatementResult::End {
            assert_eq!(request.advance().await?, StatementResult::End);
        }
        assert_eq!(client.active_mars_request_count(), 0);

        assert_eq!(request.get_return_status(), Some(7));
        let values = request.get_return_values();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].param_name, "@x");
        assert_eq!(values[0].value, ColumnValues::Int(42));
        let messages: Vec<_> = request
            .info_messages()
            .iter()
            .map(|info| info.message.clone())
            .collect();
        assert_eq!(messages, ["from the procedure"]);

        drop(request);
        client.close_connection().await?;
        Ok(())
    }

    #[tokio::test]
    async fn live_mars_per_sid_cancel_preserves_sibling() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        client
            .execute("CREATE TABLE #after_cancel (v INT)".to_string(), ())
            .await?;
        client.close_query().await?;
        let mut r_slow = client.create_request()?;
        let mut r_sibling = client.create_request()?;

        // Both stall mid-result on SMP flow control, so at the cancel the server
        // is still running r_slow's batch and sending r_sibling's rows.
        r_slow
            .execute(
                concat!(
                    "SELECT TOP (5000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n, REPLICATE(N'Z', 400) AS pad FROM ",
                    stall_rows!(),
                    "; INSERT INTO #after_cancel VALUES (1)"
                )
                .to_string(),
                (),
            )
            .await?;
        r_sibling
            .execute(
                concat!(
                    "SELECT TOP (2000) CAST(ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT) AS n, REPLICATE(N'Y', 400) AS pad FROM ",
                    stall_rows!()
                )
                .to_string(),
                (),
            )
            .await?;

        assert!(r_slow.next_row().await?.is_some());
        assert_eq!(expect_int(&r_sibling.next_row().await?.unwrap()), 1);

        r_slow.abandon_query(10).await?;
        assert!(!r_slow.has_open_batch());

        for n in 2..=2000 {
            assert_eq!(expect_int(&r_sibling.next_row().await?.unwrap()), n);
        }
        assert!(r_sibling.next_row().await?.is_none());
        r_sibling.close_query().await?;

        // ATTENTION stopped the batch before its INSERT; a drain would have run it.
        let row = first_row(&mut client, "SELECT COUNT(*) FROM #after_cancel").await?;
        assert_eq!(expect_int(&row), 0);
        assert!(!client.is_connection_dead());
        client.close_connection().await?;
        Ok(())
    }

    #[tokio::test]
    async fn live_mars_concurrent_dae_streamed_plp_and_select()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        let mut r_sel = client.create_request()?;
        let mut r_dae = client.create_request()?;

        r_sel
            .execute(
                "SELECT v FROM (VALUES (1),(2),(3)) AS t(v) ORDER BY v".to_string(),
                (),
            )
            .await?;
        assert_eq!(expect_int(&r_sel.next_row().await?.unwrap()), 1);

        let status = r_dae
            .begin_sp_executesql(
                "SELECT DATALENGTH(@payload)".to_string(),
                vec![RpcParameter::data_at_exec(
                    Some("@payload".to_string()),
                    StatusFlags::NONE,
                    StreamedSqlType::VarBinaryMax,
                )],
                (),
            )
            .await?;
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

        r_dae.write_streamed_chunk(&vec![0xABu8; 4096]).await?;
        assert_eq!(expect_int(&r_sel.next_row().await?.unwrap()), 2);
        r_dae.write_streamed_chunk(&vec![0xCDu8; 4096]).await?;
        let done = r_dae.end_streamed_param().await?;
        assert_eq!(done, StreamedParamStatus::Complete(StatementResult::Rows));

        let row = r_dae.next_row().await?.unwrap();
        assert_eq!(
            match &row[0] {
                ColumnValues::BigInt(n) => *n,
                other => panic!("expected BigInt datalength, got {other:?}"),
            },
            8192
        );
        r_dae.close_query().await?;

        assert_eq!(expect_int(&r_sel.next_row().await?.unwrap()), 3);
        r_sel.close_query().await?;

        client.close_connection().await?;
        Ok(())
    }

    /// Every client of a MARS connection shares its prepared handles, keyed by
    /// statement ids the connection never issues twice, not even after a reset
    /// forgets the handles: each statement, reused, runs its own SQL.
    #[tokio::test]
    async fn live_mars_concurrent_prepared_statements() -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        let mut r1 = client.create_request()?;
        let mut r2 = client.create_request()?;
        let int = |name: &str, value: i32| {
            vec![RpcParameter::new(
                Some(name.to_string()),
                StatusFlags::NONE,
                SqlType::Int(Some(value)),
            )]
        };

        let mut stmt1 = PreparedStatement::new("SELECT @a + 1");
        let mut stmt2 = PreparedStatement::new("SELECT @b * 2");
        let mut orphan1 = None;
        let mut orphan2 = None;

        // Prepared, then reused through their handles: a statement prepared
        // again would get a new id.
        let mut prepared_ids = None;
        for (a, b) in [(10, 21), (5, 4)] {
            r1.execute_prepared(&mut stmt1, int("@a", a), &mut orphan1, ())
                .await?;
            r2.execute_prepared(&mut stmt2, int("@b", b), &mut orphan2, ())
                .await?;
            assert_eq!(expect_int(&r1.next_row().await?.unwrap()), a + 1);
            assert_eq!(expect_int(&r2.next_row().await?.unwrap()), b * 2);
            r1.close_query().await?;
            r2.close_query().await?;
            let ids = (stmt1.id(), stmt2.id());
            assert_eq!(*prepared_ids.get_or_insert(ids), ids);
        }

        client.try_prepare_reset_connection(false)?;
        let mut r3 = client.create_request()?;
        // Carries the reset, so the statement prepared next comes after it.
        r3.execute("SELECT 1".to_string(), ()).await?;
        r3.close_query().await?;
        assert!(!client.reset_pending());
        let mut stmt3 = PreparedStatement::new("SELECT @c - 1");
        let mut orphan3 = None;
        r3.execute_prepared(&mut stmt3, int("@c", 7), &mut orphan3, ())
            .await?;
        assert_eq!(expect_int(&r3.next_row().await?.unwrap()), 6);
        r3.close_query().await?;
        r3.execute_prepared(&mut stmt1, int("@a", 1), &mut orphan1, ())
            .await?;
        assert_eq!(expect_int(&r3.next_row().await?.unwrap()), 2);
        r3.close_query().await?;
        r3.execute_prepared(&mut stmt2, int("@b", 3), &mut orphan2, ())
            .await?;
        assert_eq!(expect_int(&r3.next_row().await?.unwrap()), 6);
        r3.close_query().await?;

        for stmt in [&mut stmt1, &mut stmt2, &mut stmt3] {
            if let Some(id) = stmt.take_id() {
                r3.unprepare(id, ()).await?;
            }
        }

        client.close_connection().await?;
        Ok(())
    }

    #[tokio::test]
    async fn live_mars_bulk_copy_concurrent_with_select() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        client
            .execute("CREATE TABLE #mars_bcp (id INT NOT NULL)".to_string(), ())
            .await?;
        client.close_query().await?;

        let mut r_sel = client.create_request()?;
        r_sel
            .execute(
                "SELECT v FROM (VALUES (1),(2),(3)) AS t(v) ORDER BY v".to_string(),
                (),
            )
            .await?;
        assert_eq!(expect_int(&r_sel.next_row().await?.unwrap()), 1);

        struct IdRow(i32);
        #[async_trait::async_trait]
        impl BulkLoadRow for IdRow {
            async fn write_to_packet(
                &self,
                writer: &mut mssql_tds::message::bulk_load::StreamingBulkLoadWriter<'_>,
                column_index: &mut usize,
            ) -> mssql_tds::core::TdsResult<()> {
                writer
                    .write_column_value(*column_index, &ColumnValues::Int(self.0))
                    .await?;
                *column_index += 1;
                Ok(())
            }
        }

        let mut r_bcp = client.create_request()?;
        {
            let mut bcp: BulkCopy<'_> = r_bcp.bulk_copy("#mars_bcp").await?.batch_size(10);
            let rows = vec![IdRow(10), IdRow(20)];
            let result = bcp.write_to_server_zerocopy(rows).await?;
            assert_eq!(result.rows_affected, 2);
        }

        assert_eq!(expect_int(&r_sel.next_row().await?.unwrap()), 2);
        assert_eq!(expect_int(&r_sel.next_row().await?.unwrap()), 3);
        r_sel.close_query().await?;

        client.close_connection().await?;
        Ok(())
    }

    /// 2048 rows of 8000 bytes (16 MiB) from a row source every supported version has.
    const LARGE_READ: &str = concat!(
        "SELECT TOP (2048) CAST(REPLICATE('x', 8000) AS VARBINARY(8000)) AS v FROM ",
        stall_rows!()
    );
    const LARGE_ROWS: usize = 2048;

    fn check_large_row(row: &[ColumnValues]) {
        match row.first() {
            Some(ColumnValues::Bytes(v)) => {
                assert!(v.len() == 8000 && v[0] == b'x' && v[7999] == b'x');
            }
            other => panic!("expected 8000 bytes, got {other:?}"),
        }
    }

    /// Reads the rest of the current result, checking every row.
    async fn read_large(rs: &mut impl ResultSet) -> mssql_tds::core::TdsResult<usize> {
        let mut rows = 0;
        while let Some(row) = rs.next_row().await? {
            check_large_row(&row);
            rows += 1;
        }
        Ok(rows)
    }

    /// Window growth needs a block of one session's packets read at 32 MiB/s or
    /// faster (`SmpSessionCore::count_toward_growth`), so a debug build on a
    /// loaded or remote host may never grow. Growth counts are asserted exactly
    /// only when a session read its rows at one and a half times that rate,
    /// timed from the first as a block is timed from its first packet: the
    /// server's time to that row counts toward no block.
    const FAST_READ_BYTES_PER_SEC: f64 = 48.0 * 1024.0 * 1024.0;

    /// Whether one session read `rows` rows fast enough for its window growth to
    /// be deterministic. The host decides, so the read rate is recorded
    /// (`EMPIRICAL window growth`), and each assertion records the oracle it
    /// applies. Readers that share the connection's time each count only their own
    /// rows, as growth is judged per session.
    fn read_was_fast(rows: usize, elapsed: std::time::Duration, context: &str) -> bool {
        let rate = (rows * 8000) as f64 / elapsed.as_secs_f64();
        let fast = rate >= FAST_READ_BYTES_PER_SEC;
        eprintln!(
            "EMPIRICAL window growth: {context} read {:.1} MiB/s, {}",
            rate / (1024.0 * 1024.0),
            if fast { "fast" } else { "slow" }
        );
        fast
    }

    /// Whether the server earns a growing receive window: SQL Server 2017 or
    /// later. Other servers keep four packets and never grow
    /// (spec-ambiguities.md, MC-SMP 3.1.3.1).
    fn earns_window_growth(client: &TdsClient) -> bool {
        client.server_version().is_some_and(|v| v.major >= 14)
    }

    /// Asserts `growths` is `expected` once a fast read has grown the window
    /// (`fast`) and at most `expected` otherwise, recording the steps taken and
    /// the oracle applied: a session cached with its growth is asserted exactly
    /// after any earlier fast read, however slow the current one.
    fn assert_growths(growths: u64, expected: u64, fast: bool, context: &str) {
        let oracle = if fast { "exact" } else { "an upper bound" };
        eprintln!(
            "EMPIRICAL window growth: {context} grew {growths} of {expected} steps, asserted as {oracle}"
        );
        if fast {
            assert_eq!(growths, expected, "{context}");
        } else {
            assert!(growths <= expected, "{context}: {growths} > {expected}");
        }
    }

    /// A fast 16 MiB read grows its session's receive window to the maximum, and
    /// the session keeps that growth in the MARS session cache: the next request
    /// on the same handle, and a lease after it, reuse the grown session without
    /// growing again. A read too slow to finish growing leaves the rest to the
    /// next one, so growth since the first read never exceeds the two steps to the
    /// maximum and reaches them after any fast read.
    #[tokio::test]
    async fn live_mars_large_reads_keep_their_grown_window_across_requests()
    -> Result<(), Box<dyn std::error::Error>> {
        for encryption in [EncryptionSetting::PreferOff, EncryptionSetting::On] {
            let mut client = connect_mars(encryption).await?;
            record_transport(encryption, &client);
            let growths = |client: &TdsClient| client.mars_window_growths().expect("MARS");
            let expected = if earns_window_growth(&client) { 2 } else { 0 };
            let before = growths(&client);
            let mut grown = false;

            let mut req = client.create_request()?;
            for round in 0..2 {
                let context = format!("{encryption:?} request {round}");
                req.execute(LARGE_READ.to_string(), ()).await?;
                let started = std::time::Instant::now();
                assert_eq!(read_large(&mut req).await?, LARGE_ROWS);
                grown |= read_was_fast(LARGE_ROWS, started.elapsed(), &context);
                req.close_query().await?;
                assert_growths(growths(&client) - before, expected, grown, &context);
            }

            let handle = client.mars_handle().expect("MARS");
            let mut lease = handle.acquire_session(true, None, None).await?;
            let mut reading = std::time::Duration::ZERO;
            for _ in 0..2 {
                lease.execute(LARGE_READ.to_string(), ()).await?;
                let started = std::time::Instant::now();
                assert_eq!(read_large(&mut *lease).await?, LARGE_ROWS);
                reading += started.elapsed();
                lease.close_query().await?;
            }
            let context = format!("{encryption:?} lease");
            grown |= read_was_fast(2 * LARGE_ROWS, reading, &context);
            assert_growths(growths(&client) - before, expected, grown, &context);
            lease.release();

            client.close_connection().await?;
        }
        Ok(())
    }

    /// Two fast readers share the connection's window growth while a third request
    /// waits unread; every result arrives intact.
    #[tokio::test]
    async fn live_mars_interleaved_large_reads_share_window_growth()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut client = connect_mars(EncryptionSetting::On).await?;
        let before = client.mars_window_growths().expect("MARS");
        let mut paused = client.create_request()?;
        let mut r1 = client.create_request()?;
        let mut r2 = client.create_request()?;
        paused.execute(LARGE_READ.to_string(), ()).await?;
        r1.execute(LARGE_READ.to_string(), ()).await?;
        r2.execute(LARGE_READ.to_string(), ()).await?;

        let started = std::time::Instant::now();
        for _ in 0..LARGE_ROWS {
            check_large_row(&r1.next_row().await?.expect("r1 row"));
            check_large_row(&r2.next_row().await?.expect("r2 row"));
        }
        assert!(r1.next_row().await?.is_none());
        assert!(r2.next_row().await?.is_none());
        // Each reader's window grows on its own rate, so the gate counts one
        // reader's rows. The readers share one growth pool: fast, they take at
        // least two growth steps, and until a session closes and returns its
        // growth, the pool caps them at three together where pools of their own
        // would allow four.
        let fast = read_was_fast(LARGE_ROWS, started.elapsed(), "interleaved r1");
        let grew = client.mars_window_growths().expect("MARS") - before;
        let expected = match (earns_window_growth(&client), fast) {
            (false, _) => 0..=0,
            (true, true) => 2..=3,
            (true, false) => 0..=3,
        };
        eprintln!(
            "EMPIRICAL window growth: interleaved r1 and r2 grew {grew} steps, expected {expected:?}"
        );
        assert!(expected.contains(&grew), "fast {fast}: {grew} growth steps");
        r1.close_query().await?;
        r2.close_query().await?;

        assert_eq!(read_large(&mut paused).await?, LARGE_ROWS);
        paused.close_query().await?;
        client.close_connection().await?;
        Ok(())
    }

    async fn first_row(
        client: &mut TdsClient,
        sql: &str,
    ) -> mssql_tds::core::TdsResult<Vec<ColumnValues>> {
        client.execute(sql.to_string(), ()).await?;
        let row = client.next_row().await?.expect("a row");
        client.close_query().await?;
        Ok(row)
    }

    /// An operation dropped while SQL Server still runs its request is cancelled
    /// with ATTENTION, not closed with FIN, which would put the server session in
    /// the kill state and fail the connection's next request with Msg 596
    /// (spec-ambiguities.md, MC-SMP 3.1.4.4). Each is dropped once the server
    /// runs its WAITFOR, and the ATTENTION stops the batch there: the transaction
    /// the batch began is rolled back with it while the USE it ran first lands,
    /// and the USE after the WAITFOR never runs (MS-TDS 2.2.1.7 there). A batch
    /// run to its end would leave no transaction either, as SQL Server rolls back
    /// one a MARS batch leaves open (Msg 3997), but would end in `msdb`. A sibling
    /// reading meanwhile is unaffected. A primary-client command dropped while it
    /// runs settles the same way.
    #[tokio::test]
    async fn live_mars_dropped_running_requests_are_cancelled_without_a_fin()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut monitor = connect_mars(EncryptionSetting::PreferOff).await?;
        for encryption in [EncryptionSetting::PreferOff, EncryptionSetting::On] {
            let mut client = connect_mars(encryption).await?;
            record_transport(encryption, &client);
            let spid = expect_int(&first_row(&mut client, "SELECT CAST(@@SPID AS int)").await?);
            let mut sibling = client.create_request()?;
            sibling
                .execute(
                    "SELECT v FROM (VALUES (1),(2)) AS t(v) ORDER BY v".to_string(),
                    (),
                )
                .await?;
            assert_eq!(expect_int(&sibling.next_row().await?.unwrap()), 1);

            let mut request = client.create_request()?;
            let completed = tokio::select! {
                executed = request.execute(
                    "USE tempdb; BEGIN TRAN; WAITFOR DELAY '00:00:03'; USE msdb; SELECT 1"
                        .to_string(),
                    (),
                ) => Some(executed),
                () = until_waitfor_runs(&mut monitor, spid) => None,
            };
            assert!(
                completed.is_none(),
                "{encryption:?}: the batch still runs, {completed:?}"
            );
            drop(request);
            assert_eq!(expect_int(&sibling.next_row().await?.unwrap()), 2);
            assert!(sibling.next_row().await?.is_none());
            sibling.close_query().await?;
            drop(sibling);

            client.wait_for_mars_idle(Some(10), None).await?;
            let settled = client.mars_unparsed_settlements().expect("MARS");
            assert_eq!(
                (settled.attentions, settled.withdrawals),
                (1, 0),
                "{encryption:?}"
            );
            let row = first_row(&mut client, "SELECT @@TRANCOUNT, DB_NAME()").await?;
            assert_eq!(expect_int(&row), 0, "{encryption:?}");
            assert_eq!(
                expect_str(&row, 1),
                "tempdb",
                "{encryption:?}: the batch stopped at its WAITFOR"
            );

            let completed = tokio::select! {
                executed = client.execute(
                    "WAITFOR DELAY '00:00:03'; USE msdb; SELECT 1".to_string(),
                    (),
                ) => Some(executed),
                () = until_waitfor_runs(&mut monitor, spid) => None,
            };
            assert!(
                completed.is_none(),
                "{encryption:?}: the command still runs, {completed:?}"
            );
            client.close_query().await?;
            client.wait_for_mars_idle(Some(10), None).await?;
            assert_eq!(
                client.mars_unparsed_settlements().expect("MARS").attentions,
                2,
                "{encryption:?}"
            );
            let row = first_row(&mut client, "SELECT 7, DB_NAME()").await?;
            assert_eq!(expect_int(&row), 7);
            assert_eq!(
                expect_str(&row, 1),
                "tempdb",
                "{encryption:?}: the command stopped at its WAITFOR"
            );
            assert!(!client.is_connection_dead());
            client.close_connection().await?;
        }
        monitor.close_connection().await?;
        Ok(())
    }

    /// A request dropped while its message is still being sent is withdrawn with a
    /// header-only EOM | IGNORE packet, which SQL Server answers with a single
    /// DONE_ERROR (MS-TDS 2.2.1.7), and its session is reused; closing it with FIN
    /// would kill the server session (spec-ambiguities.md, MC-SMP 3.1.4.4). A drop
    /// that misses the send settles otherwise, so attempts repeat until one
    /// withdraws.
    #[tokio::test]
    async fn live_mars_request_dropped_mid_send_is_withdrawn()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = format!("SELECT 1 /*{}*/", "x".repeat(16 << 20));
        for encryption in [EncryptionSetting::PreferOff, EncryptionSetting::On] {
            let mut client = connect_mars(encryption).await?;
            record_transport(encryption, &client);
            let mut withdrawals = 0;
            for attempt in 0..5 {
                let mut request = client.create_request()?;
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(2),
                    request.execute(batch.clone(), ()),
                )
                .await;
                drop(request);
                client.wait_for_mars_idle(Some(10), None).await?;
                assert!(
                    !client.is_connection_dead(),
                    "{encryption:?} attempt {attempt}"
                );
                assert_eq!(expect_int(&first_row(&mut client, "SELECT 7").await?), 7);
                withdrawals = client
                    .mars_unparsed_settlements()
                    .expect("MARS")
                    .withdrawals;
                if withdrawals > 0 {
                    break;
                }
            }
            assert!(withdrawals > 0, "{encryption:?}: no drop came mid-send");
            client.close_connection().await?;
        }
        Ok(())
    }

    /// A bulk copy dropped while SQL Server waits for the data its INSERT BULK
    /// preamble announced (MS-TDS 2.2.6.1) is cancelled with ATTENTION; one
    /// dropped partway through its BulkLoad message is withdrawn with EOM | IGNORE.
    /// Either way no row lands and the connection carries on.
    #[tokio::test]
    async fn live_mars_bulk_copy_dropped_before_or_during_its_data_is_settled()
    -> Result<(), Box<dyn std::error::Error>> {
        struct StallingRow {
            id: i32,
            /// Notified when this row is reached, which then never finishes.
            stall: Option<std::sync::Arc<tokio::sync::Notify>>,
        }
        #[async_trait::async_trait]
        impl BulkLoadRow for StallingRow {
            async fn write_to_packet(
                &self,
                writer: &mut mssql_tds::message::bulk_load::StreamingBulkLoadWriter<'_>,
                column_index: &mut usize,
            ) -> mssql_tds::core::TdsResult<()> {
                if let Some(reached) = &self.stall {
                    reached.notify_one();
                    std::future::pending::<()>().await;
                }
                writer
                    .write_column_value(*column_index, &ColumnValues::Int(self.id))
                    .await?;
                *column_index += 1;
                Ok(())
            }
        }

        for encryption in [EncryptionSetting::PreferOff, EncryptionSetting::On] {
            let mut client = connect_mars(encryption).await?;
            record_transport(encryption, &client);
            client
                .execute("CREATE TABLE #stalled (id INT NOT NULL)".to_string(), ())
                .await?;
            client.close_query().await?;
            // Rows sent before the stall, and the (attentions, withdrawals) so far.
            for (sent, settled) in [(0, (1, 0)), (20_000, (1, 1))] {
                let mut request = client.create_request()?;
                {
                    let mut bcp = request.bulk_copy("#stalled").await?;
                    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
                    let rows =
                        (0..sent)
                            .map(|id| StallingRow { id, stall: None })
                            .chain(std::iter::once(StallingRow {
                                id: -1,
                                stall: Some(std::sync::Arc::clone(&reached)),
                            }));
                    // Waiting for the stalling row, not a fixed time, keeps a slow
                    // server from cancelling the copy before its data is on the wire.
                    tokio::select! {
                        copied = bcp.write_to_server_zerocopy(rows) => {
                            panic!("{encryption:?} {sent}: the copy stalls, got {copied:?}");
                        }
                        reached = tokio::time::timeout(
                            std::time::Duration::from_secs(30),
                            reached.notified(),
                        ) => {
                            reached.unwrap_or_else(|_| {
                                panic!("{encryption:?} {sent}: the copy reaches its stalling row")
                            });
                        }
                    }
                }
                drop(request);
                client.wait_for_mars_idle(Some(10), None).await?;
                let counts = client.mars_unparsed_settlements().expect("MARS");
                assert_eq!(
                    (counts.attentions, counts.withdrawals),
                    settled,
                    "{encryption:?} {sent}"
                );
                let row = first_row(&mut client, "SELECT COUNT(*) FROM #stalled").await?;
                assert_eq!(expect_int(&row), 0, "{encryption:?} {sent}");
            }
            assert!(!client.is_connection_dead());
            client.close_connection().await?;
        }
        Ok(())
    }
}
